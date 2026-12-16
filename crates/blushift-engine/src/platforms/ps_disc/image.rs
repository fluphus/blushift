use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::super::{
    DiscKind, MetadataStatus, PlatformConfidence, PlatformEvidence, PlatformKind, PlatformScan,
    ScanInputKind, local_path_syntax,
};

const DATA: u64 = 2048;
pub(super) const MAX_CNF: u64 = 64 * 1024;
pub(super) const BOOT_HEADER_SIZE: usize = 52;
const RAW: u64 = 2352;
const SYNC: [u8; 12] = [0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0];

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::platforms) struct Image {
    #[serde(flatten)]
    pub scan: PlatformScan,
    pub boot_path: String,
    pub track_count: usize,
    pub first_data_frame: u64,
    #[serde(skip)]
    pub files: Vec<PathBuf>,
}

fn input_error(error: std::io::Error) -> String {
    format!("读取光盘镜像失败：{error}")
}

pub(super) fn regular(path: &Path) -> Result<u64, String> {
    if !local_path_syntax(path) {
        return Err("需要本机普通文件路径".into());
    }
    let metadata = path.symlink_metadata().map_err(input_error)?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(format!("不是非空普通文件：{}", path.display()));
    }
    Ok(metadata.len())
}

fn extension(path: &Path, name: &str) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(name))
}

struct Layout {
    files: Vec<PathBuf>,
    tracks: usize,
    sector: u64,
    mode: Option<u8>,
    start: u64,
    end: u64,
}

fn frames(text: &str) -> Option<u64> {
    let mut fields = text.split(':').map(|field| {
        if field.len() > 3 || !field.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        field.parse::<u32>().ok()
    });
    let minutes = fields.next()??;
    let seconds = fields.next()??;
    let frames = fields.next()??;
    (seconds < 60 && frames < 75 && fields.next().is_none())
        .then_some((u64::from(minutes) * 60 + u64::from(seconds)) * 75 + u64::from(frames))
}

fn cue(path: &Path) -> Result<Layout, String> {
    if regular(path)? > 256 * 1024 {
        return Err("CUE 超过 256 KiB".into());
    }
    let text = fs::read_to_string(path).map_err(input_error)?;
    let mut layout = Layout {
        files: vec![path.into()],
        tracks: 0,
        sector: RAW,
        mode: None,
        start: 0,
        end: 0,
    };
    let mut file_size = 0;
    let mut needs_track = false;
    let mut needs_index = false;
    let mut previous = None;
    let mut pregap = None;
    for line in text.lines().map(str::trim) {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        let rest = rest.trim();
        match word.to_ascii_uppercase().as_str() {
            "FILE" if !needs_track && !needs_index => {
                let (name, kind) = rest.rsplit_once(' ').ok_or("CUE FILE 缺少类型")?;
                let name = if let Some(name) = name.trim_end().strip_prefix('"') {
                    name.strip_suffix('"').ok_or("CUE 文件名引号不匹配")?
                } else {
                    name
                };
                if !kind.eq_ignore_ascii_case("BINARY")
                    || name.contains(['/', '\\', ':', '"'])
                    || !extension(Path::new(name), "bin")
                    || layout.files.len() > 99
                {
                    return Err("CUE 只接受同目录的 BINARY .bin 文件".into());
                }
                let track = path.with_file_name(name);
                if layout.files.contains(&track) {
                    return Err("CUE 重复引用同一文件".into());
                }
                file_size = regular(&track)?;
                layout.files.push(track);
                needs_track = true;
                previous = None;
            }
            "TRACK" if file_size > 0 && !needs_index && layout.tracks < 99 => {
                let (number, mode) = rest.split_once(' ').ok_or("CUE 缺少轨道类型")?;
                let mode = mode.trim().to_ascii_uppercase();
                if number.parse::<usize>().ok() != Some(layout.tracks + 1) {
                    return Err("CUE 轨号必须从 01 连续递增".into());
                }
                if layout.tracks == 0 {
                    match mode.as_str() {
                        "MODE1/2352" => layout.mode = Some(1),
                        "MODE2/2352" => layout.mode = Some(2),
                        "MODE1/2048" | "MODE2/2048" => layout.sector = DATA,
                        _ => return Err("CUE 首轨必须是 2048 或 2352 字节的数据轨".into()),
                    }
                    layout.end = file_size / layout.sector;
                } else if mode != "AUDIO" || (layout.files.len() == 2 && layout.sector != RAW) {
                    return Err("仅支持首轨数据、后续音频的 CUE 布局".into());
                }
                let stride = if layout.tracks == 0 {
                    layout.sector
                } else {
                    RAW
                };
                if !file_size.is_multiple_of(stride) {
                    return Err("CUE 轨道文件不是完整扇区".into());
                }
                layout.tracks += 1;
                needs_track = false;
                needs_index = true;
                pregap = None;
            }
            "INDEX" if !needs_track && layout.tracks > 0 => {
                let (index, value) = rest.split_once(' ').ok_or("CUE 缺少索引时间")?;
                if index.len() > 2 || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err("CUE 索引编号无效".into());
                }
                let at = frames(value.trim()).ok_or("CUE 时间无效")?;
                let stride = if layout.tracks == 1 {
                    layout.sector
                } else {
                    RAW
                };
                if at >= file_size / stride || previous.is_some_and(|last| at <= last) {
                    return Err("CUE 索引越界或未递增".into());
                }
                previous = Some(at);
                match index.parse::<u8>() {
                    Ok(0) if needs_index && pregap.is_none() => pregap = Some(at),
                    Ok(1) if needs_index => {
                        needs_index = false;
                        if layout.tracks == 1 {
                            layout.start = at;
                        } else if layout.tracks == 2 && layout.files.len() == 2 {
                            layout.end = pregap.unwrap_or(at);
                        }
                    }
                    Ok(2..=99) if !needs_index => {}
                    _ => return Err("CUE 轨内索引顺序无效".into()),
                }
            }
            "PREGAP" if needs_index && frames(rest).is_some() => {}
            "" | "REM" | "POSTGAP" | "FLAGS" | "ISRC" | "CATALOG" | "TITLE" | "PERFORMER"
            | "SONGWRITER" | "CDTEXTFILE" => {}
            _ => return Err(format!("CUE 指令不支持或顺序错误：{word}")),
        }
    }
    if layout.tracks == 0 || needs_track || needs_index || layout.end <= layout.start {
        return Err("CUE 缺少数据轨、INDEX 01 或有效长度".into());
    }
    Ok(layout)
}

struct Track {
    file: File,
    layout: Layout,
}

impl Track {
    fn open(path: &Path) -> Result<Self, String> {
        if extension(path, "cue") {
            let layout = cue(path)?;
            let file = File::open(&layout.files[1]).map_err(input_error)?;
            return Ok(Self { file, layout });
        }
        if !extension(path, "iso") && !extension(path, "bin") {
            return Err("请选择 ISO、单轨 BIN 或 CUE 文件".into());
        }
        let size = regular(path)?;
        let mut file = File::open(path).map_err(input_error)?;
        let mut sync = [0; 12];
        file.read_exact(&mut sync).map_err(input_error)?;
        let sector = if size.is_multiple_of(RAW) && sync == SYNC {
            RAW
        } else {
            DATA
        };
        if !size.is_multiple_of(sector) {
            return Err("镜像不是完整扇区".into());
        }
        Ok(Self {
            file,
            layout: Layout {
                files: vec![path.into()],
                tracks: 1,
                sector,
                mode: None,
                start: 0,
                end: size / sector,
            },
        })
    }

    fn sector(&mut self, lba: u64) -> Result<[u8; 2048], String> {
        let index = self.layout.start + lba;
        if index >= self.layout.end {
            return Err("ISO9660 扇区超出数据轨".into());
        }
        self.file
            .seek(SeekFrom::Start(index * self.layout.sector))
            .map_err(input_error)?;
        if self.layout.sector == RAW {
            let mut header = [0; 16];
            self.file.read_exact(&mut header).map_err(input_error)?;
            if header[..12] != SYNC
                || !matches!(header[15], 1 | 2)
                || self.layout.mode.is_some_and(|mode| mode != header[15])
            {
                return Err("CD 数据扇区同步字或模式无效".into());
            }
            if header[15] == 2 {
                let mut sub = [0; 8];
                self.file.read_exact(&mut sub).map_err(input_error)?;
                if sub[..4] != sub[4..] || sub[2] & 0x20 != 0 {
                    return Err("引导数据不是有效的 Mode 2 Form 1 扇区".into());
                }
            }
        }
        let mut data = [0; 2048];
        self.file.read_exact(&mut data).map_err(input_error)?;
        Ok(data)
    }

    fn root(&mut self) -> Result<Extent, String> {
        for lba in 16..32 {
            let descriptor = self.sector(lba)?;
            if &descriptor[1..7] != b"CD001\x01" || descriptor[0] == 255 {
                break;
            }
            if descriptor[0] == 1 {
                let sectors = both(&descriptor[80..88])?;
                if sectors > self.layout.end - self.layout.start
                    || sectors <= lba
                    || descriptor[128..132] != [0, 8, 8, 0]
                    || descriptor[156] != 34
                {
                    return Err("ISO9660 卷长度或逻辑扇区异常".into());
                }
                self.layout.end = self.layout.start + sectors;
                return self.extent(&descriptor[156..190], true);
            }
        }
        Err("没有 ISO9660 主卷".into())
    }

    fn extent(&self, record: &[u8], directory: bool) -> Result<Extent, String> {
        let lba = both(&record[2..10])?;
        let size = both(&record[10..18])?;
        if lba < 16
            || size == 0
            || lba + size.div_ceil(DATA) > self.layout.end - self.layout.start
            || (directory && size > 4 * 1024 * 1024)
            || record[1] != 0
            || record[25] & 0xfe != if directory { 2 } else { 0 }
            || record[26..28] != [0, 0]
        {
            return Err("ISO9660 引导条目越界、类型错误或不连续".into());
        }
        Ok(Extent { lba, size })
    }

    fn find(&mut self, dir: Extent, name: &str, directory: bool) -> Result<Option<Extent>, String> {
        let mut found = None;
        for offset in 0..dir.size.div_ceil(DATA) {
            let block = self.sector(dir.lba + offset)?;
            let mut slice = &block[..(dir.size - offset * DATA).min(DATA) as usize];
            while let Some(&length) = slice.first().filter(|&&value| value != 0) {
                let length = usize::from(length);
                if length < 34 || length > slice.len() || 33 + usize::from(slice[32]) > length {
                    return Err("ISO9660 目录记录被截断".into());
                }
                let (record, tail) = slice.split_at(length);
                slice = tail;
                let raw = &record[33..33 + usize::from(record[32])];
                let raw = raw.strip_suffix(b";1").unwrap_or(raw);
                if raw
                    .strip_suffix(b".")
                    .unwrap_or(raw)
                    .eq_ignore_ascii_case(name.as_bytes())
                {
                    if found.is_some() {
                        return Err(format!("引导条目 {name} 重复"));
                    }
                    found = Some(self.extent(record, directory)?);
                }
            }
        }
        Ok(found)
    }
}

#[derive(Clone, Copy)]
struct Extent {
    lba: u64,
    size: u64,
}

fn both(bytes: &[u8]) -> Result<u64, String> {
    let value = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    if bytes[4..8] != value.to_be_bytes() {
        return Err("ISO9660 双字节序字段不一致".into());
    }
    Ok(u64::from(value))
}

pub(super) fn boot(text: &str, mounted: bool) -> Result<(PlatformKind, String), String> {
    let mut result = None;
    for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
        let platform = match key.trim().to_ascii_uppercase().as_str() {
            "BOOT" => PlatformKind::Ps1,
            "BOOT2" => PlatformKind::Ps2,
            _ => continue,
        };
        let value = value.trim().trim_end_matches('\0');
        let (device, path) = match value.split_once(':') {
            Some(parts) => parts,
            None if !mounted => ("cdrom", value),
            None => return Err("SYSTEM.CNF 未指定光盘设备".into()),
        };
        if result.is_some() || !matches!(device.to_ascii_lowercase().as_str(), "cdrom" | "cdrom0") {
            return Err("SYSTEM.CNF 的启动指令冲突或不指向光盘".into());
        }
        // 映射到挂载文件系统时必须明确指定光盘，禁止 UNC、重复根分隔符或尾点别名。
        let path = path.strip_suffix(";1").unwrap_or(path);
        let path = if mounted {
            path.strip_prefix(['/', '\\']).unwrap_or(path)
        } else {
            path.trim_start_matches(['/', '\\']).trim_end_matches('.')
        };
        let path = path.replace('\\', "/");
        if path.split('/').count() > 8
            || path.split('/').any(|part| {
                part.is_empty()
                    || part.len() > 128
                    || part.ends_with('.')
                    || !part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            })
        {
            return Err("SYSTEM.CNF 启动路径无效".into());
        }
        result = Some((platform, path));
    }
    result.ok_or_else(|| "SYSTEM.CNF 缺少 BOOT 或 BOOT2".into())
}

fn serial(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    (bytes.len() == 11
        && bytes[4] == b'_'
        && bytes[8] == b'.'
        && bytes[..4].iter().all(u8::is_ascii_alphabetic)
        && bytes[5..8].iter().all(u8::is_ascii_digit)
        && bytes[9..].iter().all(u8::is_ascii_digit))
    .then(|| {
        format!(
            "{}-{}{}",
            name[..4].to_ascii_uppercase(),
            &name[5..8],
            &name[9..]
        )
    })
}

pub(in crate::platforms) fn inspect(path: &Path) -> Result<Image, String> {
    let mut track = Track::open(path)?;
    let root = track.root()?;
    let config = track.find(root, "SYSTEM.CNF", false)?;
    let (platform, boot_path) = if let Some(config) = config {
        if config.size > MAX_CNF {
            return Err("SYSTEM.CNF 超过 64 KiB".into());
        }
        let mut bytes = Vec::new();
        for offset in 0..config.size.div_ceil(DATA) {
            bytes.extend_from_slice(&track.sector(config.lba + offset)?);
        }
        boot(
            &String::from_utf8_lossy(&bytes[..config.size as usize]),
            false,
        )?
    } else {
        (PlatformKind::Ps1, "PSX.EXE".into())
    };
    let mut entry = root;
    let mut parts = boot_path.split('/').peekable();
    while let Some(name) = parts.next() {
        entry = track
            .find(entry, name, parts.peek().is_some())?
            .ok_or_else(|| format!("缺少引导文件或目录 {name}"))?;
    }
    let header = track.sector(entry.lba)?;
    let kind = boot_header(platform, &header, entry.size)
        .ok_or_else(|| format!("{boot_path} 被截断或与启动平台不符"))?;
    let mut scan = PlatformScan::new(path, ScanInputKind::IsoFile);
    scan.platform = platform;
    scan.confidence = PlatformConfidence::Strong;
    scan.media_family = DiscKind::Data;
    scan.sector_size = track.layout.sector as u32;
    scan.title_id = serial(boot_path.rsplit('/').next().unwrap());
    scan.size_bytes = Some(track.layout.files.iter().try_fold(0u64, |sum, file| {
        sum.checked_add(regular(file)?)
            .ok_or("镜像长度溢出".to_string())
    })?);
    scan.metadata_status = MetadataStatus::Partial;
    scan.evidence.push(PlatformEvidence::new(
        if config.is_some() {
            "systemCnf"
        } else {
            "psxFallback"
        },
        format!("{boot_path} · {kind}"),
    ));
    Ok(Image {
        scan,
        boot_path,
        track_count: track.layout.tracks,
        first_data_frame: track.layout.start,
        files: track.layout.files,
    })
}

/// 镜像目录记录和挂载卷共用同一组可执行文件格式与长度检查。
pub(super) fn boot_header(
    platform: PlatformKind,
    header: &[u8],
    size: u64,
) -> Option<&'static str> {
    let header = header.get(..BOOT_HEADER_SIZE)?;
    let word = |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap()) as u64;
    match platform {
        PlatformKind::Ps1
            if &header[..8] == b"PS-X EXE" && word(28) > 0 && DATA + word(28) <= size =>
        {
            Some("PS-X EXE")
        }
        PlatformKind::Ps2
            if &header[..7] == b"\x7fELF\x01\x01\x01"
                && header[16..20] == [2, 0, 8, 0]
                && word(28) >= 52
                && header[40..44] == [52, 0, 32, 0]
                && header[44..46] != [0, 0]
                && word(28) + 32 * u64::from(u16::from_le_bytes([header[44], header[45]]))
                    <= size =>
        {
            Some("MIPS ELF32")
        }
        _ => None,
    }
}
