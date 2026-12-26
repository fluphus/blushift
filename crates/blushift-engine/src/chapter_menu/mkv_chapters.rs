//! 只读单版次、线性 Matroska 章节。只解析有界的 EBML 头、Info、Chapters 和小型轨道表，
//! 按父元素边界跳过其他内容，不搜索字节签名，也不跟随文件中的链接或 SeekPosition。

use super::{
    ChapterMarkDto, ChapterScanDto, MAX_CHAPTER_NAME_CHARS, MAX_CHAPTERS, apply, coded, codes,
};
use blushift_core::chapter::split::SplitTracks;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path};

const EBML: u32 = 0x1a45_dfa3;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_a966;
const TRACKS: u32 = 0x1654_ae6b;
const CHAPTERS: u32 = 0x1043_a770;
const CLUSTER: u32 = 0x1f43_b675;
const VOID: u32 = 0xec;
const CRC32: u32 = 0xbf;

const MAX_HEADER_BYTES: u64 = 4096;
const MAX_INFO_BYTES: u64 = 256 * 1024;
const MAX_TRACK_HINT_BYTES: u64 = 1024 * 1024;
const MAX_CHAPTER_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOP_LEVEL: usize = 4096;
// Concert remuxes often contain a cluster per second. Only manual splitting
// needs to reach EOF when no chapter table exists. Cap those skips separately.
const MAX_SPLIT_CLUSTERS: usize = 65_536;
const MAX_CHILDREN: usize = 4096;

fn unsupported(message: impl Into<String>) -> String {
    coded(codes::MKV_UNSUPPORTED, message)
}

fn invalid_time(message: impl Into<String>) -> String {
    coded(codes::CHAPTER_TIME_INVALID, message)
}

fn io_error(error: io::Error) -> String {
    match error.kind() {
        io::ErrorKind::NotFound => coded(codes::MKV_NOT_FOUND, "找不到 MKV 文件或其父目录"),
        io::ErrorKind::UnexpectedEof => unsupported("MKV 的 EBML 元素被截断"),
        _ => coded(
            codes::CHAPTER_IO_FAILED,
            format!("读取 MKV 章节失败：{error}"),
        ),
    }
}

fn unsafe_path() -> String {
    coded(
        codes::MKV_INPUT_INVALID,
        "请选择本机普通 .mkv 文件的绝对路径，不能包含链接、重解析点或上级目录跳转",
    )
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[cfg(windows)]
fn single_link(file: &File) -> Result<bool, String> {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    // std::os::windows::fs::MetadataExt::number_of_links 尚未稳定。
    #[repr(C)]
    #[derive(Default)]
    struct FileStandardInfo {
        allocation_size: i64,
        end_of_file: i64,
        number_of_links: u32,
        delete_pending: u8,
        directory: u8,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: RawHandle,
            class: i32,
            info: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    let mut info = FileStandardInfo::default();
    // SAFETY: FileStandardInfo (1) 使用上面的 FILE_STANDARD_INFO 布局，句柄和缓冲区在调用期间有效。
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            1,
            (&mut info as *mut FileStandardInfo).cast(),
            std::mem::size_of::<FileStandardInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(info.number_of_links == 1)
}

fn open_source(source: &str) -> Result<(File, u64), String> {
    let path = Path::new(source);
    if source.chars().count() > apply::MAX_MKV_PATH_CHARS
        || !path.is_absolute()
        || !crate::platforms::local_path_syntax(path)
        || path.components().count() > 256
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(unsafe_path());
    }
    // 不枚举设备。仅在用户显式指定该路径时排除网络映射盘和光驱。
    #[cfg(all(windows, not(test)))]
    {
        use crate::disc::drives::{DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE, real_drive_type};
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return Err(unsafe_path());
        };
        let std::path::Prefix::Disk(letter) = prefix.kind() else {
            return Err(unsafe_path());
        };
        if !matches!(
            real_drive_type(char::from(letter)),
            DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK
        ) {
            return Err(unsafe_path());
        }
    }
    // 自根向下先检查目录，避免 symlink_metadata(子路径) 跟随父目录链接。
    #[cfg(windows)]
    let mut parents = Vec::new();
    let mut current = std::path::PathBuf::new();
    for part in path.parent().ok_or_else(unsafe_path)?.components() {
        current.push(part);
        if matches!(part, Component::Normal(_)) {
            #[cfg(windows)]
            let meta = {
                use std::os::windows::fs::OpenOptionsExt;
                // 持有各级目录直到文件打开，不共享删除权限，避免路径中途被替换。
                // FILE_READ_ATTRIBUTES / FILE_SHARE_READ|WRITE /
                // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT。
                let dir = OpenOptions::new()
                    .access_mode(0x80)
                    .share_mode(3)
                    .custom_flags(0x0200_0000 | 0x0020_0000)
                    .open(&current)
                    .map_err(io_error)?;
                let meta = dir.metadata().map_err(io_error)?;
                parents.push(dir);
                meta
            };
            #[cfg(not(windows))]
            let meta = current.symlink_metadata().map_err(io_error)?;
            if !meta.is_dir() || is_link(&meta) {
                return Err(unsafe_path());
            }
        }
    }
    let before = path.symlink_metadata().map_err(io_error)?;
    if !before.is_file() || is_link(&before) {
        return Err(unsafe_path());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000).share_mode(1); // OPEN_REPARSE_POINT，仅读共享
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    let file = options.open(path).map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() || is_link(&meta) {
        return Err(unsafe_path());
    }
    if meta.len() == 0 {
        return Err(coded(codes::MKV_INPUT_INVALID, "MKV 文件为空"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 || (meta.dev(), meta.ino()) != (before.dev(), before.ino()) {
            return Err(unsafe_path());
        }
    }
    #[cfg(windows)]
    if !single_link(&file)? {
        return Err(unsafe_path());
    }
    Ok((file, meta.len()))
}

/// 读 ID 时保留标记位，读长度时去掉标记位，保留全 1 的“未知长度”语义。
fn vint(reader: &mut impl Read, id: bool) -> Result<Option<u64>, String> {
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf[..1]).map_err(io_error)?;
    let width = buf[0].leading_zeros() as usize + 1;
    let max_width = if id { 4 } else { 8 };
    if width > max_width {
        return Err(unsupported("MKV 的 EBML 元素 ID 或长度编码非法"));
    }
    reader.read_exact(&mut buf[1..width]).map_err(io_error)?;
    let marker = 0x80 >> (width - 1);
    let head = if id { buf[0] } else { buf[0] & (marker - 1) };
    let value = buf[1..width]
        .iter()
        .fold(u64::from(head), |n, b| (n << 8) | u64::from(*b));
    let mask = (1 << (width * 7)) - 1;
    if id && (value & mask == mask || (width > 1 && value & mask < mask >> 7)) {
        return Err(unsupported("MKV 包含保留或非最短编码的 EBML 元素 ID"));
    }
    if !id && value == mask {
        return Ok(None);
    }
    Ok(Some(value))
}

fn header(reader: &mut impl Read) -> Result<(u32, Option<u64>), String> {
    let id = vint(reader, true)?.ok_or_else(|| unsupported("无效的 EBML ID"))? as u32;
    let size = vint(reader, false)?;
    if id == CRC32 && size != Some(4) {
        return Err(unsupported("MKV 的 CRC-32 元素长度无效"));
    }
    Ok((id, size))
}

fn unknown_size() -> String {
    unsupported("MKV 元素长度未知，无法安全确定章节边界")
}

fn bad_size() -> String {
    unsupported("MKV 元素长度超出父元素或文件边界")
}

/// 只用于已限长的内存块。每次必消费一个完整元素，遇错即终止。
fn fields(mut bytes: &[u8]) -> impl Iterator<Item = Result<(u32, &[u8]), String>> {
    let mut count = 0;
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let result = (|| {
            count += 1;
            if count > MAX_CHILDREN {
                return Err(unsupported("MKV 元数据的子元素数量超限"));
            }
            let (id, size) = header(&mut bytes)?;
            let len = usize::try_from(size.ok_or_else(unknown_size)?).map_err(|_| bad_size())?;
            let (data, remaining) = bytes.split_at_checked(len).ok_or_else(bad_size)?;
            bytes = remaining;
            Ok((id, data))
        })();
        if result.is_err() {
            bytes = &[];
        }
        Some(result)
    })
}

fn uint(data: &[u8]) -> Result<u64, String> {
    if !(1..=8).contains(&data.len()) {
        return Err(unsupported("MKV 无符号整数长度必须为 1–8 字节"));
    }
    Ok(data.iter().fold(0, |n, b| (n << 8) | u64::from(*b)))
}

fn once<T>(slot: &mut Option<T>, value: T, name: &str) -> Result<(), String> {
    if slot.replace(value).is_some() {
        return Err(unsupported(format!(
            "MKV 包含重复的 {name}，无法确定唯一章节时间轴"
        )));
    }
    Ok(())
}

fn check_matroska(data: &[u8]) -> Result<(), String> {
    let mut doc_type = None;
    for field in fields(data) {
        match field? {
            (0x4282, data) => once(&mut doc_type, data, "DocType")?,
            (0x42f7, data) if uint(data)? != 1 => {
                return Err(unsupported("不支持此 EBML 读取版本"));
            }
            (0x4285, data) if !(1..=4).contains(&uint(data)?) => {
                return Err(unsupported("不支持此 Matroska 读取版本"));
            }
            (0x42f2, data) if uint(data)? != 4 => {
                return Err(unsupported("Matroska 的 EBMLMaxIDLength 无效"));
            }
            (0x42f3, data) if !(1..=8).contains(&uint(data)?) => {
                return Err(unsupported("Matroska 的 EBMLMaxSizeLength 无效"));
            }
            _ => {}
        }
    }
    if doc_type != Some(b"matroska".as_slice()) {
        return Err(unsupported("文件不是 Matroska MKV，缺少正确的 DocType"));
    }
    Ok(())
}

/// 与核心库的时长换算一致。这里需要同一文件句柄、完整 Info 边界和明确错误，
/// 不能用只探测文件前缀、缺失时返回 None 的分割时长探测替代。
fn duration_ns(info: &[u8]) -> Result<u64, String> {
    let mut scale = None;
    let mut duration = None;
    for field in fields(info) {
        match field? {
            (0x002a_d7b1, data) => once(&mut scale, uint(data)?, "TimestampScale")?,
            (0x4489, data) => {
                let ticks = match data.len() {
                    4 => f64::from(f32::from_be_bytes(data.try_into().map_err(|_| bad_size())?)),
                    8 => f64::from_be_bytes(data.try_into().map_err(|_| bad_size())?),
                    _ => return Err(invalid_time("MKV Duration 必须是 4 或 8 字节浮点数")),
                };
                once(&mut duration, ticks, "Duration")?;
            }
            (0x003c_b923 | 0x003e_b923, _) => return Err(unsupported("不支持链接前后分段的 MKV")),
            _ => {}
        }
    }
    let ticks =
        duration.ok_or_else(|| invalid_time("MKV 的 Info 缺少 Duration，无法核对章节范围"))?;
    let scale = scale.unwrap_or(1_000_000);
    if !(1..=apply::MAX_CHAPTER_START_NS).contains(&scale) {
        return Err(invalid_time("MKV 的 TimestampScale 超出有效范围"));
    }
    let ns = (ticks * scale as f64).round();
    if !(1.0..=apply::MAX_CHAPTER_START_NS as f64).contains(&ns) {
        return Err(invalid_time(
            "MKV 总时长或时间刻度无效，时长须大于零且不超过 100 小时",
        ));
    }
    Ok(ns as u64)
}

fn display_name(display: &[u8]) -> Result<&str, String> {
    let mut name = None;
    for field in fields(display) {
        match field? {
            (0x85, bytes) => {
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| coded(codes::CHAPTER_NAME_INVALID, "MKV 章节名称不是有效 UTF-8"))?
                    .trim_end_matches('\0');
                if text.chars().count() > MAX_CHAPTER_NAME_CHARS
                    || text.chars().any(|ch| ch.is_control() || ch == '\u{fffd}')
                {
                    return Err(coded(
                        codes::CHAPTER_NAME_INVALID,
                        format!(
                            "MKV 章节名称含控制字符、乱码或超过 {MAX_CHAPTER_NAME_CHARS} 个字符"
                        ),
                    ));
                }
                once(&mut name, text.trim(), "ChapString")?;
            }
            (0x437c | 0x437d | 0x437e | VOID | CRC32, _) => {}
            (id, _) => return Err(unsupported(format!("未知的 ChapterDisplay 元素 0x{id:X}"))),
        }
    }
    name.ok_or_else(|| unsupported("MKV 的 ChapterDisplay 缺少 ChapString"))
}

struct Atom {
    uid: Option<u64>,
    start: u64,
    end: Option<u64>,
    name: String,
    multiple_displays: bool,
}

fn chapter_atom(data: &[u8]) -> Result<Atom, String> {
    let mut start = None;
    let mut end = None;
    let mut uid = None;
    let mut hidden = None;
    let mut enabled = None;
    let mut name = "";
    let mut displays = 0;
    for field in fields(data) {
        match field? {
            // ChapterTimeStart/End 本身就是 ns，不能再乘 Info.TimestampScale。
            (0x91, value) => once(&mut start, uint(value)?, "ChapterTimeStart")?,
            (0x92, value) => once(&mut end, uint(value)?, "ChapterTimeEnd")?,
            (0x73c4, value) => once(&mut uid, uint(value)?, "ChapterUID")?,
            (0x98, value) => once(&mut hidden, uint(value)?, "ChapterFlagHidden")?,
            (0x4598, value) => once(&mut enabled, uint(value)?, "ChapterFlagEnabled")?,
            (0x80, value) => {
                displays += 1;
                let title = display_name(value)?;
                if name.is_empty() {
                    name = title;
                }
            }
            (0xb6, _) => return Err(unsupported("不支持嵌套的 MKV 章节，无法无歧义地展平时间轴")),
            (0x6e67 | 0x6ebc, _) => {
                return Err(unsupported("不支持引用外部 Segment 或其他版次的 MKV 章节"));
            }
            (0x8f | 0x6944 | 0x4588, _) => {
                return Err(unsupported("不支持限轨、带播放指令或跳过标记的 MKV 章节"));
            }
            (0x5654 | 0x63c3 | VOID | CRC32, _) => {}
            (id, _) => return Err(unsupported(format!("未知的 MKV 章节元素 0x{id:X}"))),
        }
    }
    if hidden.unwrap_or(0) != 0 || enabled.unwrap_or(1) != 1 {
        return Err(unsupported("不支持隐藏、禁用或标志异常的 MKV 章节"));
    }
    Ok(Atom {
        uid,
        start: start.ok_or_else(|| invalid_time("MKV 章节缺少 ChapterTimeStart"))?,
        end,
        name: name.to_owned(),
        multiple_displays: displays > 1,
    })
}

fn no_chapters() -> String {
    coded(
        codes::CHAPTERS_EMPTY,
        "MKV 中没有内嵌章节，请选择含章节的文件或使用蓝光播放列表",
    )
}

fn chapters(data: &[u8]) -> Result<Vec<Atom>, String> {
    let mut edition = None;
    for field in fields(data) {
        match field? {
            (0x45b9, entry) if edition.is_none() => edition = Some(entry),
            (0x45b9, _) => return Err(unsupported("MKV 含多个版次，无法在单条时间轴中安全编辑")),
            (VOID | CRC32, _) => {}
            (id, _) => return Err(unsupported(format!("未知的 MKV Chapters 元素 0x{id:X}"))),
        }
    }
    let mut atoms = Vec::new();
    let mut uids = std::collections::BTreeSet::new();
    let mut edition_uid = None;
    let mut hidden = None;
    let mut ordered = None;
    let mut default = None;
    for field in fields(edition.ok_or_else(no_chapters)?) {
        match field? {
            (0x45bc, value) => once(&mut edition_uid, uint(value)?, "EditionUID")?,
            (0x45bd, value) => once(&mut hidden, uint(value)?, "EditionFlagHidden")?,
            (0x45dd, value) => once(&mut ordered, uint(value)?, "EditionFlagOrdered")?,
            (0x45db, value) => once(&mut default, uint(value)?, "EditionFlagDefault")?,
            (0xb6, value) => {
                if atoms.len() >= MAX_CHAPTERS {
                    return Err(coded(
                        codes::CHAPTER_TOO_MANY,
                        format!("MKV 内嵌章节超过 {MAX_CHAPTERS} 个"),
                    ));
                }
                let atom = chapter_atom(value)?;
                if atom.uid.is_some_and(|uid| uid == 0 || !uids.insert(uid)) {
                    return Err(unsupported("MKV 的 ChapterUID 为零或重复"));
                }
                atoms.push(atom);
            }
            (0x4520 | VOID | CRC32, _) => {}
            (id, _) => return Err(unsupported(format!("未知的 MKV 版次元素 0x{id:X}"))),
        }
    }
    if ordered.unwrap_or(0) != 0 {
        return Err(unsupported(
            "不支持有序章节（EditionFlagOrdered），其播放顺序可能不同于文件时间轴",
        ));
    }
    if edition_uid == Some(0) {
        return Err(unsupported("MKV 的 EditionUID 不能为零"));
    }
    if hidden.unwrap_or(0) != 0 || default.unwrap_or(0) > 1 {
        return Err(unsupported("不支持隐藏或标志异常的 MKV 版次"));
    }
    if atoms.is_empty() {
        return Err(no_chapters());
    }
    Ok(atoms)
}

struct ChapterMetadata {
    duration: u64,
    atoms: Vec<Atom>,
    tracks: Option<SplitTracks>,
}

/// 仅按顶层元素的已知长度定位。通常到第一个 Cluster 即停；后置 Chapters
/// 也只读取有限个元素头，不把任何 Cluster、Attachments 或 Cues 载入内存。
fn metadata(
    reader: &mut (impl Read + Seek),
    file_len: u64,
    for_split: bool,
) -> Result<ChapterMetadata, String> {
    let mut offset = 0;
    let mut in_segment = false;
    let mut duration = None;
    let mut atoms = None;
    let mut tracks = None;
    let mut saw_tracks = false;
    let mut valid_split_table = false;
    let mut has_cluster_data = false;
    let mut count = 0;
    let mut clusters = 0;
    while offset < file_len {
        reader.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        let mut bounded = reader.by_ref().take(file_len - offset);
        let (id, size) = header(&mut bounded)?;
        if for_split && id == CLUSTER {
            clusters += 1;
        } else {
            count += 1;
        }
        if count > MAX_TOP_LEVEL || clusters > MAX_SPLIT_CLUSTERS {
            return Err(unsupported(
                "MKV 顶层元素过多，无法在只读扫描上限内定位 Info 和 Chapters",
            ));
        }
        let payload = file_len - bounded.limit();
        let size = match size {
            Some(size) => size,
            None if id == SEGMENT => file_len - payload,
            None => return Err(unknown_size()),
        };
        let end = payload
            .checked_add(size)
            .filter(|&pos| pos <= file_len)
            .ok_or_else(bad_size)?;
        if offset == 0 && id != EBML {
            return Err(unsupported("文件不是有效的 Matroska MKV，缺少 EBML 文件头"));
        }
        let limit = match id {
            EBML if offset == 0 => MAX_HEADER_BYTES,
            SEGMENT if !in_segment => {
                if end != file_len {
                    return Err(unsupported("不支持多个 Segment 或 Segment 外的尾随数据"));
                }
                in_segment = true;
                offset = payload;
                continue;
            }
            VOID | CRC32 => {
                offset = end;
                continue;
            }
            _ if !in_segment => return Err(unsupported("MKV 缺少有效的 Segment")),
            INFO => MAX_INFO_BYTES,
            CHAPTERS => MAX_CHAPTER_BYTES,
            CLUSTER if duration.is_some() && atoms.is_some() => break,
            // 在已验证的同一文件上限量读取一次。轨道提示不影响章节读取，
            // 拆分时会重新检查，不能将过大、重复或未知的表视为没有 FLAC。
            TRACKS => {
                if !saw_tracks && size <= MAX_TRACK_HINT_BYTES {
                    let mut data = vec![0; size as usize];
                    reader.read_exact(&mut data).map_err(io_error)?;
                    tracks = SplitTracks::from_table(&data);
                    valid_split_table = tracks.is_some();
                } else {
                    // A single large table can still be read by the full
                    // split pipeline. Never accept a second Tracks element.
                    valid_split_table = !saw_tracks;
                    tracks = None;
                }
                saw_tracks = true;
                offset = end;
                continue;
            }
            // SeekHead、Attachments、Cues、Tags 以及后置元数据之前的 Cluster。
            0x114d_9b74 | 0x1941_a469 | 0x1c53_bb6b | 0x1254_c367 | CLUSTER => {
                has_cluster_data |= id == CLUSTER && size > 0;
                offset = end;
                continue;
            }
            _ => return Err(unsupported(format!("MKV 顶层元素 0x{id:X} 未知或位置异常"))),
        };
        if size > limit {
            return Err(unsupported(format!(
                "MKV 元数据 0x{id:X} 过大，超过 {limit} 字节"
            )));
        }
        let mut data = vec![0; size as usize];
        reader.read_exact(&mut data).map_err(io_error)?;
        match id {
            EBML => check_matroska(&data)?,
            INFO => once(&mut duration, duration_ns(&data)?, "Info")?,
            CHAPTERS => once(&mut atoms, chapters(&data)?, "Chapters")?,
            _ => unreachable!(),
        }
        offset = end;
    }
    if !in_segment {
        return Err(unsupported("MKV 缺少 Segment"));
    }
    // 只有读完 Segment 仍未遇到 Chapters，才允许手动切点。已出现的空版次、
    // 损坏或歧义章节仍由 chapters() 严格拒绝，不能按 CHAPTERS_EMPTY 错误码兜底。
    let atoms = match atoms {
        Some(atoms) => atoms,
        None if for_split => Vec::new(),
        None => return Err(no_chapters()),
    };
    let duration = duration.ok_or_else(|| invalid_time("MKV 缺少 Info，无法核对章节时间"))?;
    if atoms.is_empty() && (!valid_split_table || !has_cluster_data) {
        return Err(unsupported(
            "MKV 没有可用的轨道表或媒体簇，无法建立拆分时间轴",
        ));
    }
    Ok(ChapterMetadata {
        duration,
        atoms,
        tracks,
    })
}

pub(super) fn scan(source: &str, for_split: bool) -> Result<ChapterScanDto, String> {
    if source.chars().any(char::is_control) {
        return Err(unsafe_path());
    }
    let source = source.trim();
    let (mut file, len) = open_source(source)?;
    let ChapterMetadata {
        duration: total_duration_ns,
        atoms,
        tracks,
    } = metadata(&mut file, len, for_split)?;
    let (flac_track_ids, subtitle_track_ids, true_hd_track_ids) = match tracks {
        Some(ids) => (Some(ids.flac), Some(ids.subtitles), ids.true_hd),
        None => (None, None, Vec::new()),
    };
    let mut chapters = Vec::with_capacity(atoms.len());
    let mut embedded_names = Vec::with_capacity(atoms.len());
    let mut warnings = Vec::new();
    if atoms.iter().any(|atom| atom.multiple_displays) {
        warnings.push(
            "部分章节有多个显示名称，仅取首个非空名称。写回会替换全部原章节名称。".to_owned(),
        );
    }
    let mut atoms = atoms.into_iter().peekable();
    while let Some(atom) = atoms.next() {
        let index = chapters.len();
        let next = atoms.peek().map_or(total_duration_ns, |next| next.start);
        let end = atom.end.unwrap_or(next);
        if atom.start >= total_duration_ns || atom.start >= next {
            return Err(invalid_time(format!(
                "MKV 第 {} 章起点未严格递增或超出文件时长",
                index + 1
            )));
        }
        if end <= atom.start || end > next || end > total_duration_ns {
            return Err(invalid_time(format!(
                "MKV 第 {} 章终点无效、与下一章重叠或超出文件时长",
                index + 1
            )));
        }
        chapters.push(ChapterMarkDto {
            index,
            start_ns: atom.start,
            duration_ns: end - atom.start,
        });
        embedded_names.push(atom.name);
    }
    Ok(ChapterScanDto {
        source: source.to_owned(),
        playlist_path: source.to_owned(),
        iso: false,
        playlist_id: None,
        playlist_version: String::new(),
        auto_selected: false,
        playlists_scanned: 0,
        playitem_count: 0,
        multi_segment: false,
        seamless_connection: false,
        total_duration_ns,
        playitems: Vec::new(),
        marks_total: chapters.len(),
        marks_ignored: 0,
        chapters,
        embedded_names,
        flac_track_ids,
        true_hd_track_ids,
        subtitle_track_ids,
        candidates: Vec::new(),
        warnings,
        timestamp_source: "mkv",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapter_menu::{chapter_scan, chapter_scan_for_ipc};
    use crate::deps::test_support::TempDir;
    use serde_json::json;
    use std::io::Cursor;

    fn element(id: u32, payload: impl AsRef<[u8]>) -> Vec<u8> {
        let payload = payload.as_ref();
        let mut bytes = id.to_be_bytes()[(id.leading_zeros() / 8) as usize..].to_vec();
        // 混合 1、2、8 字节 VINT，覆盖非最短（预留）长度编码。
        let len = payload.len();
        if len < 127 {
            bytes.push(0x80 | len as u8);
        } else if len < 16_383 {
            bytes.extend((0x4000 | len as u16).to_be_bytes());
        } else {
            bytes.extend(((1 << 56) | len as u64).to_be_bytes());
        }
        bytes.extend(payload);
        bytes
    }

    fn doc_type(name: &[u8]) -> Vec<u8> {
        element(EBML, element(0x4282, name))
    }

    fn file(segment: Vec<u8>) -> Vec<u8> {
        [doc_type(b"matroska"), element(SEGMENT, segment)].concat()
    }

    fn info(ms: f64) -> Vec<u8> {
        element(INFO, element(0x4489, ms.to_be_bytes()))
    }

    fn atom(start: u64, extra: Vec<u8>) -> Vec<u8> {
        element(0xb6, [element(0x91, start.to_be_bytes()), extra].concat())
    }

    fn edition(body: Vec<u8>) -> Vec<u8> {
        element(CHAPTERS, element(0x45b9, body))
    }

    fn fixture(body: Vec<u8>) -> Vec<u8> {
        file([info(3000.0), edition(body)].concat())
    }

    fn read_bytes(bytes: &[u8]) -> Result<ChapterScanDto, String> {
        let dir = TempDir::new("mkv-scan");
        let path = dir.write("片名.MkV", bytes);
        chapter_scan(path.to_str().unwrap().into(), Some(json!(null)))
    }

    fn rejects(bytes: &[u8], expected: &str) {
        let error = read_bytes(bytes).unwrap_err();
        assert!(error.contains(expected), "expected {expected}, got {error}");
    }

    #[test]
    fn split_scan_only_allows_missing_chapters_after_a_complete_scan() {
        use crate::webui::ipc::{DispatchError, dispatch};

        let dir = TempDir::new("mkv-split-scan");
        let cluster = element(CLUSTER, edition(atom(42, vec![])));
        let tracks = element(TRACKS, track(7, 2, b"A_TRUEHD", vec![]));
        let path = dir.write(
            "movie.mkv",
            &file([info(3000.), tracks, cluster.clone()].concat()),
        );
        let source = path.to_str().unwrap();
        let strict = chapter_scan(source.into(), None).unwrap_err();
        assert!(strict.starts_with("[CHAPTERS_EMPTY]"));
        for args in [
            json!({ "source": source }),
            json!({ "source": source, "forSplit": null }),
            json!({ "source": source, "forSplit": false }),
        ] {
            assert_eq!(
                dispatch(None, "chapter_scan", &args),
                Err(DispatchError::Rejected(strict.clone()))
            );
        }
        let scan = || chapter_scan_for_ipc(source.into(), None, Some(true)).unwrap();
        let json = serde_json::to_value(scan()).unwrap();
        assert_eq!(json["timestampSource"], "mkv");
        assert_eq!(json["totalDurationNs"], 3_000_000_000u64);
        assert_eq!(json["marksTotal"], 0);
        assert_eq!(json["chapters"], json!([]));
        assert_eq!(json["embeddedNames"], json!([]));
        assert_eq!(json["trueHdTrackIds"], json!([0]));
        let args = json!({ "source": source, "mplsId": null, "forSplit": true });
        assert_eq!(dispatch(None, "chapter_scan", &args).unwrap(), json);

        // 遇到 Cluster 不能提前判定缺章，后置的真实章节仍要解析和校验。
        let after = edition(atom(17, element(0x80, element(0x85, "序章"))));
        dir.write("movie.mkv", &file([info(3000.), cluster, after].concat()));
        let strict = chapter_scan(source.into(), None).unwrap();
        assert_eq!(strict.chapters[0].start_ns, 17);
        assert_eq!(
            serde_json::to_value(scan()).unwrap(),
            serde_json::to_value(strict).unwrap()
        );
    }

    #[test]
    fn split_scan_handles_long_concert_without_chapters_and_bounds_cluster_skips() {
        let cluster = element(CLUSTER, element(0xe7, [0]));
        let read = |n| {
            let tracks = element(TRACKS, track(1, 1, b"V_VP8", vec![]));
            let bytes = file([info(9_000_000.), tracks, cluster.repeat(n)].concat());
            let len = bytes.len() as u64;
            metadata(&mut std::io::Cursor::new(bytes), len, true)
        };
        assert!(read(9_000).unwrap().atoms.is_empty());
        assert!(read(MAX_SPLIT_CLUSTERS + 1).is_err());
    }

    #[test]
    fn split_scan_rejects_invalid_duration_and_present_but_invalid_chapters() {
        let dir = TempDir::new("mkv-split-invalid");
        let reject = |segment, expected: &str| {
            let path = dir.write("movie.mkv", &file(segment));
            let error =
                chapter_scan_for_ipc(path.to_str().unwrap().into(), None, Some(true)).unwrap_err();
            assert!(error.contains(expected), "expected {expected}, got {error}");
        };
        for segment in [
            vec![],
            element(INFO, []),
            info(0.),
            info(f64::NAN),
            info(360_000_001.),
        ] {
            reject(segment, "CHAPTER_TIME_INVALID");
        }
        reject(info(1.).repeat(2), "重复的 Info");
        let tracks = element(TRACKS, track(1, 1, b"V_VP8", vec![]));
        reject([info(1.), tracks.clone()].concat(), "MKV_UNSUPPORTED");
        reject([info(1.), element(CLUSTER, [])].concat(), "MKV_UNSUPPORTED");
        let cluster = element(CLUSTER, element(0xe7, [0]));
        for tables in [
            element(TRACKS, []),
            element(TRACKS, [0xff]),
            tracks.repeat(2),
        ] {
            reject(
                [info(1.), tables, cluster.clone()].concat(),
                "MKV_UNSUPPORTED",
            );
        }
        reject(
            [info(1.), tracks, element(CLUSTER, [])].concat(),
            "MKV_UNSUPPORTED",
        );
        for (extra, expected) in [
            (element(CHAPTERS, []), "CHAPTERS_EMPTY"),
            (edition(vec![]), "CHAPTERS_EMPTY"),
            (edition(element(0xb6, [])), "CHAPTER_TIME_INVALID"),
            (edition(atom(1_000_000, vec![])), "CHAPTER_TIME_INVALID"),
            (edition(atom(0, vec![])).repeat(2), "重复的 Chapters"),
            (element(CHAPTERS, element(0x45b9, []).repeat(2)), "多个版次"),
            (edition(vec![0xb6, 0xff]), "长度未知"),
            (element(VOID, []).repeat(MAX_TOP_LEVEL), "顶层元素过多"),
        ] {
            reject([info(1.), element(CLUSTER, []), extra].concat(), expected);
        }
    }

    #[test]
    fn returns_exact_ns_aligned_titles_and_no_playlist_or_synthetic_zero() {
        let display = |text: &str| element(0x80, element(0x85, text));
        let chapters = edition(
            [
                atom(123, [display(" 序章 & 序曲 "), display("Intro")].concat()),
                atom(1_250_000_987, element(0x92, 1_750_000_000u64.to_be_bytes())),
                atom(2_000_000_000, display("Finale")),
            ]
            .concat(),
        );
        let info = element(
            INFO,
            [
                element(0x4489, 1500.25f32.to_be_bytes()),
                element(0x002a_d7b1, 2_000_000u32.to_be_bytes()),
            ]
            .concat(),
        );
        let data = file([element(VOID, [0; 512]), chapters, info].concat());
        let dto = read_bytes(&data).unwrap();
        assert_eq!(dto.timestamp_source, "mkv");
        assert_eq!(dto.source, dto.playlist_path);
        assert!(dto.playlist_path.ends_with("片名.MkV"));
        assert!(!dto.iso && !dto.auto_selected && !dto.multi_segment && !dto.seamless_connection);
        assert!(dto.playlist_id.is_none() && dto.playlist_version.is_empty());
        assert!(dto.playitems.is_empty() && dto.candidates.is_empty());
        assert_eq!((dto.playlists_scanned, dto.playitem_count), (0, 0));
        assert_eq!((dto.marks_total, dto.marks_ignored), (3, 0));
        assert_eq!(dto.total_duration_ns, 3_000_500_000);
        assert_eq!(dto.chapters.len(), 3);
        assert_eq!(dto.embedded_names, ["序章 & 序曲", "", "Finale"]);
        assert_eq!(dto.warnings.len(), 1);
        assert_eq!(dto.chapters[0].start_ns, 123);
        assert_eq!(dto.chapters[0].duration_ns, 1_250_000_864);
        assert_eq!(dto.chapters[1].start_ns, 1_250_000_987);
        assert_eq!(dto.chapters[1].duration_ns, 499_999_013);
        assert_eq!(dto.chapters[2].duration_ns, 1_000_500_000);
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["timestampSource"], "mkv");
        assert_eq!(value["playlistId"], json!(null));
        assert_eq!(value["embeddedNames"], json!(["序章 & 序曲", "", "Finale"]));
        assert_eq!(value["chapters"][2]["index"], 2);
    }

    fn track(number: u8, kind: u8, codec: &[u8], extra: Vec<u8>) -> Vec<u8> {
        element(
            0xae,
            [
                element(0xd7, [number]),
                element(0x83, [kind]),
                element(0x86, codec),
                extra,
            ]
            .concat(),
        )
    }

    #[test]
    fn track_hints_are_optional_and_do_not_block_chapter_review() {
        let mut private = [0u8; 42];
        private[..8].copy_from_slice(b"fLaC\x80\x00\x00\x22");
        private[18..26].copy_from_slice(&((48000u64 << 44) | (23 << 36)).to_be_bytes());
        let video = track(10, 1, b"V_VP8", vec![]);
        let flac = track(17, 2, b"A_FLAC", element(0x63a2, private));
        let sub = track(5, 17, b"S_TEXT/ASS", vec![]);
        let scan = |tracks| {
            read_bytes(&file(
                [info(3000.), tracks, edition(atom(0, vec![]))].concat(),
            ))
            .unwrap()
        };
        let true_hd = track(9, 2, b"A_TRUEHD", vec![]);
        let mlp = track(7, 2, b"A_MLP", vec![]);
        let mixed = scan(element(
            TRACKS,
            [video.clone(), flac, sub, true_hd.clone(), mlp].concat(),
        ));
        let json = serde_json::to_value(&mixed).unwrap();
        assert_eq!(json["flacTrackIds"], json!([1]));
        assert_eq!(json["subtitleTrackIds"], json!([2]));
        assert_eq!(json["trueHdTrackIds"], json!([3]));
        let plain = scan(element(TRACKS, video));
        assert_eq!(plain.flac_track_ids, Some(vec![]));
        assert_eq!(plain.subtitle_track_ids, Some(vec![]));
        assert!(plain.true_hd_track_ids.is_empty());
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("trueHdTrackIds")
                .is_none()
        );
        for raw in [
            vec![],
            element(TRACKS, [0xff]),
            element(TRACKS, true_hd).repeat(2),
            element(TRACKS, vec![0; MAX_TRACK_HINT_BYTES as usize + 1]),
        ] {
            let missing = scan(raw);
            assert!(missing.flac_track_ids.is_none() && missing.subtitle_track_ids.is_none());
            assert!(missing.true_hd_track_ids.is_empty());
            assert_eq!(missing.chapters, plain.chapters);
        }
    }

    #[test]
    fn never_estimates_missing_duration_or_repairs_an_invalid_timeline() {
        let valid = edition(atom(0, vec![]));
        rejects(&file(valid.clone()), "缺少 Info");
        for bad in [f64::NAN, f64::INFINITY, 0.0, -2.0, 360_000_001.0] {
            rejects(
                &file([info(bad), valid.clone()].concat()),
                "CHAPTER_TIME_INVALID",
            );
        }
        let ticks = element(0x4489, 12.0f32.to_be_bytes());
        for bad in [
            vec![],
            element(0x4489, [1, 2, 3]),
            [ticks.clone(), element(0x002a_d7b1, [0])].concat(),
        ] {
            rejects(
                &file([element(INFO, bad), valid.clone()].concat()),
                "CHAPTER_TIME_INVALID",
            );
        }
        rejects(
            &file([element(INFO, ticks.repeat(2)), valid].concat()),
            "重复的 Duration",
        );
        for bad in [
            element(0xb6, element(0x92, [10])),
            atom(3_000_000_000, vec![]),
            atom(u64::MAX, vec![]),
            atom(0, element(0x92, [0])),
            atom(2, element(0x92, [1])),
            atom(0, element(0x92, 3_000_000_001u64.to_be_bytes())),
            atom(1, vec![]).repeat(2),
            [atom(2, vec![]), atom(1, vec![])].concat(),
            [atom(0, element(0x92, [10])), atom(9, vec![])].concat(),
        ] {
            rejects(&fixture(bad), "CHAPTER_TIME_INVALID");
        }
        rejects(
            &fixture(atom(0, element(0x91, [3]))),
            "重复的 ChapterTimeStart",
        );
        rejects(&fixture(element(0xb6, element(0x91, [0; 9]))), "整数长度");
    }

    #[test]
    fn rejects_ambiguous_or_non_linear_chapters_instead_of_silently_flattening() {
        let one = atom(0, vec![]);
        let double = element(0x45b9, &one).repeat(2);
        rejects(
            &file([info(1.0), element(CHAPTERS, double)].concat()),
            "多个版次",
        );
        rejects(
            &file([info(1.0), edition(one.clone()).repeat(2)].concat()),
            "重复的 Chapters",
        );
        rejects(
            &file([info(1.0).repeat(2), edition(one.clone())].concat()),
            "重复的 Info",
        );
        rejects(
            &fixture([one.clone(), element(0x45dd, [1])].concat()),
            "有序章节",
        );
        rejects(
            &fixture([one.clone(), element(0x45bd, [1])].concat()),
            "隐藏",
        );
        for (bad, message) in [
            (one, "嵌套"),
            (element(0x6e67, [0; 16]), "外部"),
            (element(0x6ebc, [1]), "其他版次"),
            (element(0x98, [1]), "隐藏"),
            (element(0x4598, [0]), "禁用"),
            (element(0x6944, []), "播放指令"),
            (element(0x8f, []), "限轨"),
            (element(0xaa, []), "未知"),
        ] {
            rejects(&fixture(atom(0, bad)), message);
        }
        let first = atom(0, element(0x73c4, [1]));
        let second = atom(1, element(0x73c4, [1]));
        rejects(&fixture([first, second].concat()), "ChapterUID");
    }

    #[test]
    fn enforces_title_and_chapter_limits_and_preserves_unnamed_slots() {
        for text in [
            vec![0xff],
            b"broken\nname".to_vec(),
            b"bad\0name".to_vec(),
            "�".as_bytes().to_vec(),
            "章".repeat(MAX_CHAPTER_NAME_CHARS + 1).into_bytes(),
        ] {
            rejects(
                &fixture(atom(0, element(0x80, element(0x85, text)))),
                "CHAPTER_NAME_INVALID",
            );
        }
        let mut body: Vec<_> = (0..MAX_CHAPTERS)
            .flat_map(|i| atom(i as u64, vec![]))
            .collect();
        let dto = read_bytes(&fixture(body.clone())).unwrap();
        assert_eq!(dto.chapters.len(), MAX_CHAPTERS);
        assert_eq!(dto.embedded_names, vec![""; MAX_CHAPTERS]);
        body.extend(atom(MAX_CHAPTERS as u64, vec![]));
        rejects(&fixture(body), "CHAPTER_TOO_MANY");
    }

    #[test]
    fn rejects_wrong_containers_truncation_unknown_sizes_and_excessive_metadata() {
        let valid = fixture(atom(0, vec![]));
        for len in 0..valid.len() {
            for for_split in [false, true] {
                assert!(
                    metadata(&mut Cursor::new(&valid[..len]), len as u64, for_split).is_err(),
                    "{len}, for_split={for_split}"
                );
            }
        }
        rejects(b"not matroska", "MKV_UNSUPPORTED");
        rejects(&doc_type(b"webm"), "DocType");
        rejects(&file(element(0xff, [])), "保留");
        rejects(&file(element(0x4001, [])), "非最短");
        rejects(&file(element(CRC32, [1, 2])), "CRC-32");
        rejects(
            &fixture([element(0x45bc, [0]), atom(0, vec![])].concat()),
            "EditionUID",
        );
        rejects(
            &[doc_type(b"matroska"), vec![0x18, 0x53, 0x80, 0x67, 0x00]].concat(),
            "编码非法",
        );
        rejects(
            &file([info(100.0), vec![0x10, 0x43, 0xa7, 0x70, 0xff]].concat()),
            "长度未知",
        );
        rejects(&fixture(vec![0xb6, 0xff]), "长度未知");
        rejects(&fixture(vec![0xb6, 0x88, 0x91, 0x81, 0x00]), "超出");
        rejects(&fixture(vec![0xb6, 0x82, 0x91, 0x00]), "编码非法");
        rejects(&[valid, element(SEGMENT, [])].concat(), "多个 Segment");
        rejects(&file(info(100.0)), "CHAPTERS_EMPTY");
        rejects(&fixture(vec![]), "CHAPTERS_EMPTY");
        rejects(
            &file(element(INFO, vec![0; MAX_INFO_BYTES as usize + 1])),
            "过大",
        );
        rejects(
            &file(element(CHAPTERS, vec![0; MAX_CHAPTER_BYTES as usize + 1])),
            "过大",
        );
        rejects(
            &file(element(VOID, []).repeat(MAX_TOP_LEVEL)),
            "顶层元素过多",
        );
        rejects(
            &file(
                [
                    info(20.0),
                    edition(atom(0, vec![])),
                    element(VOID, []).repeat(MAX_TOP_LEVEL),
                ]
                .concat(),
            ),
            "顶层元素过多",
        );
        rejects(
            &fixture(element(VOID, []).repeat(MAX_CHILDREN + 1)),
            "子元素数量超限",
        );
    }

    #[test]
    fn never_scans_media_bytes_or_treats_embedded_signatures_as_top_level() {
        // 未知长度 Segment 合法；它的子元素仍须有界。模拟 32 GiB 媒体簇，
        // 用 seek 跳过虚拟空洞，若读取了任何媒体字节则测试立即失败。
        struct Sparse {
            bytes: Cursor<Vec<u8>>,
            hole: u64,
            size: u64,
            pos: u64,
            total_read: usize,
        }
        impl Read for Sparse {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert!(
                    self.pos >= self.hole + self.size || self.pos + buf.len() as u64 <= self.hole
                );
                let n = self.bytes.read(buf)?;
                self.pos += n as u64;
                self.total_read += n;
                Ok(n)
            }
        }
        impl Seek for Sparse {
            fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
                let SeekFrom::Start(pos) = target else {
                    panic!("unexpected seek")
                };
                let physical = if pos >= self.hole {
                    assert!(pos >= self.hole + self.size);
                    pos - self.size
                } else {
                    pos
                };
                self.bytes.set_position(physical);
                self.pos = pos;
                Ok(pos)
            }
        }
        let fake = edition(atom(4, vec![]));
        for id in [CLUSTER, 0x1941_a469, 0x114d_9b74, VOID] {
            rejects(
                &file([info(100.0), element(id, &fake)].concat()),
                "CHAPTERS_EMPTY",
            );
        }
        let mut prefix = doc_type(b"matroska");
        prefix.extend([0x18, 0x53, 0x80, 0x67, 0xff]);
        prefix.extend(info(2000.0));
        let size = 32u64 << 30;
        prefix.extend(CLUSTER.to_be_bytes());
        prefix.extend(((1 << 56) | size).to_be_bytes());
        let hole = prefix.len() as u64;
        prefix.extend(edition(atom(17, vec![])));
        let len = prefix.len() as u64 + size;
        let mut sparse = Sparse {
            bytes: Cursor::new(prefix),
            hole,
            size,
            pos: 0,
            total_read: 0,
        };
        let ChapterMetadata {
            duration, atoms, ..
        } = metadata(&mut sparse, len, false).unwrap();
        assert_eq!(duration, 2_000_000_000);
        assert_eq!(atoms[0].start, 17);
        assert!(sparse.total_read < 100);
    }

    #[test]
    fn validates_local_source_before_open_and_rejects_an_mpls_id() {
        let dir = TempDir::new("mkv-scan-path");
        let path = dir.write("movie.mkv", &fixture(atom(0, vec![])));
        let raw = path.to_str().unwrap();
        for bad in [
            "relative.mkv",
            "file:///tmp/movie.mkv",
            "//server/share/movie.mkv",
            &format!("\n{raw}"),
            &format!("{raw}\0.mkv"),
            &dir.mkdir("directory.mkv").to_string_lossy(),
            &dir.path()
                .join("directory.mkv/../movie.mkv")
                .to_string_lossy(),
        ] {
            let error = chapter_scan(bad.into(), None).unwrap_err();
            assert!(error.starts_with("[MKV_INPUT_INVALID]"), "{bad}: {error}");
            assert_eq!(
                chapter_scan_for_ipc(bad.into(), None, Some(true)).unwrap_err(),
                error
            );
        }
        #[cfg(windows)]
        for bad in [
            r"\\?\C:\movie.mkv",
            r"\\.\C:\movie.mkv",
            r"C:\NUL.mkv",
            r"C:\file:stream.mkv",
        ] {
            assert!(
                chapter_scan(bad.into(), None)
                    .unwrap_err()
                    .starts_with("[MKV_INPUT_INVALID]")
            );
        }
        let missing = dir
            .path()
            .join("missing.mkv")
            .to_string_lossy()
            .into_owned();
        assert!(
            chapter_scan(missing.clone(), Some(json!("00800")))
                .unwrap_err()
                .contains("mplsId")
        );
        assert!(
            chapter_scan(missing, None)
                .unwrap_err()
                .starts_with("[MKV_NOT_FOUND]")
        );
        assert!(
            chapter_scan(raw.into(), Some(json!(800)))
                .unwrap_err()
                .contains("mplsId")
        );
        assert!(
            chapter_scan_for_ipc(raw.into(), Some(json!(800)), Some(true))
                .unwrap_err()
                .contains("mplsId")
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rejects_linked_files_and_parent_directories() {
        let dir = TempDir::new("mkv-scan-links");
        let path = dir.write("real/movie.mkv", &fixture(atom(0, vec![])));
        let alias = dir.path().join("alias.mkv");
        let parent = dir.path().join("linked");
        let check = |p: &Path| {
            let error = chapter_scan(p.to_str().unwrap().into(), None).unwrap_err();
            assert!(error.starts_with("[MKV_INPUT_INVALID]"), "{error}");
            assert_eq!(
                chapter_scan_for_ipc(p.to_str().unwrap().into(), None, Some(true)).unwrap_err(),
                error
            );
        };
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            std::os::unix::fs::symlink(path.parent().unwrap(), &parent).unwrap();
            check(&alias);
            check(&parent.join("movie.mkv"));
        }
        #[cfg(windows)]
        {
            // 非开发者模式下 Windows 创建符号链接可能需要额外权限。
            if std::os::windows::fs::symlink_file(&path, &alias).is_ok() {
                check(&alias);
            }
            if std::os::windows::fs::symlink_dir(path.parent().unwrap(), &parent).is_ok() {
                check(&parent.join("movie.mkv"));
            }
        }
        let hard = dir.path().join("hard.mkv");
        std::fs::hard_link(&path, &hard).unwrap();
        check(&hard);
        check(&path);
    }

    #[test]
    #[ignore = "设置 BLUSHIFT_MKV_CHAPTER_FIXTURE 指向本地 mkvmerge 或 ffmpeg 生成的含章节小样"]
    fn scans_real_mkv_fixture_without_running_external_tools() {
        let path = std::env::var("BLUSHIFT_MKV_CHAPTER_FIXTURE").expect("需要真实 MKV 小样路径");
        let dto = chapter_scan(path.clone(), None).unwrap();
        assert_eq!(dto.timestamp_source, "mkv");
        assert_eq!(dto.playlist_path, path);
        assert!(!dto.chapters.is_empty());
        assert_eq!(dto.chapters.len(), dto.embedded_names.len());
        if let Some(ns) = blushift_core::chapter::split::read_mkv_duration_ns(Path::new(&path)) {
            assert_eq!(dto.total_duration_ns, ns);
        }
        eprintln!(
            "{} ns, {:?}, {:?}",
            dto.total_duration_ns, dto.chapters, dto.embedded_names
        );
    }
}
