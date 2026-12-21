//! 读取蓝光 Disc Library 的片名。只使用已选槽位的已挂载卷、本地目录或只读
//! UDF 镜像。元数据可缺失，任何失败都不影响 MakeMKV，也不从路径/卷标猜片名。

use crate::platforms::{local_path_syntax, udf};
use roxmltree::{Document, Node, ParsingOptions};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_ENTRIES: usize = 256;
const MAX_LABELS: usize = 32;
const MAX_XML: usize = 128 * 1024;
const MAX_NAME_CHARS: usize = 512;
const MAX_IMAGE_READ: usize = 16 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscLabel {
    pub language: String,
    pub name: String,
    pub number: Option<u32>,
    pub total: Option<u32>,
}

pub(crate) fn read_titles(source: &str, drive: Option<char>) -> Vec<DiscLabel> {
    Source::parse(source, drive)
        .and_then(read_source)
        .unwrap_or_default()
}

#[derive(Debug, PartialEq, Eq)]
enum Source<'a> {
    Directory(&'a Path),
    Image(&'a Path),
    Volume(char),
}

impl<'a> Source<'a> {
    fn parse(source: &'a str, drive: Option<char>) -> Option<Self> {
        if source.len() > 4096 || source.chars().any(char::is_control) {
            return None;
        }
        let (kind, value) = source.split_once(':')?;
        match kind.to_ascii_lowercase().as_str() {
            "file" | "iso" => {
                let path = Path::new(value);
                if !valid_path(path) {
                    return None;
                }
                // 显式 iso: 由 UDF 描述符确认镜像类型；备份可没有扩展名。
                Some(if kind.eq_ignore_ascii_case("file") {
                    Self::Directory(path)
                } else {
                    Self::Image(path)
                })
            }
            // MakeMKV 的 index 不是盘符，9999 是全盘位扫描。绝不自行枚举或猜测。
            "disc"
                if value.bytes().all(|b| b.is_ascii_digit())
                    && value.parse::<u32>().ok()?
                        < crate::makemkv::command::DISC_INDEX_ALL_DRIVES =>
            {
                Some(Self::Volume(drive?))
            }
            "dev" if device_matches(value, drive?) => Some(Self::Volume(drive?)),
            _ => None,
        }
    }

    fn read(
        self,
        mounted_root: impl FnOnce(char) -> Option<PathBuf>,
        local: impl FnOnce(&Path, bool) -> bool,
    ) -> Option<Vec<DiscLabel>> {
        let path = match self {
            Self::Directory(path) | Self::Image(path) => path.to_owned(),
            Self::Volume(slot) => mounted_root(slot)?,
        };
        if !valid_path(&path) || !local(&path, matches!(self, Self::Volume(_))) {
            return None;
        }
        match self {
            Self::Image(_) => {
                let parent = Directory::open(path.parent()?)?;
                read_image(open_plain(&parent.path.join(path.file_name()?), false).ok()?)
            }
            _ => read_directory(&path, matches!(self, Self::Directory(_))),
        }
    }
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute()
        && local_path_syntax(path)
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        && path.components().count() <= 128
}

#[cfg(windows)]
fn device_matches(value: &str, slot: char) -> bool {
    slot.is_ascii_alphabetic() && value.eq_ignore_ascii_case(&format!("{slot}:"))
}

#[cfg(windows)]
fn read_source(source: Source<'_>) -> Option<Vec<DiscLabel>> {
    source.read(
        |slot| super::drives::volume_root(slot).map(PathBuf::from),
        local_volume,
    )
}

#[cfg(windows)]
fn local_volume(path: &Path, optical: bool) -> bool {
    use std::path::Prefix;

    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return false;
    };
    eligible_drive(super::drives::real_drive_type(char::from(letter)), optical)
}

#[cfg(windows)]
fn eligible_drive(kind: u32, optical: bool) -> bool {
    use super::drives::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE};
    if optical {
        kind == DRIVE_CDROM
    } else {
        matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK)
    }
}

#[cfg(target_os = "linux")]
fn device_matches(value: &str, slot: char) -> bool {
    crate::linux_hw::slot_device_path(slot)
        .is_some_and(|dev| value == dev || Some(value) == dev.strip_prefix("/dev/"))
}

#[cfg(any(target_os = "linux", test))]
fn linux_mounted_root(mounts: &str, slot: char) -> Option<PathBuf> {
    use blushift_core::linux_sys::{device_path_for_slot, find_mount_for_device};
    let device = device_path_for_slot(slot)?;
    let mount = find_mount_for_device(mounts, &device)?;
    matches!(mount.fs_type.as_str(), "udf" | "iso9660").then_some(mount.mount_point)
}

#[cfg(target_os = "linux")]
fn read_source(source: Source<'_>) -> Option<Vec<DiscLabel>> {
    // 在首次文件系统查询之前拦截网络盘和自动挂载点，包括嵌在源目录中的挂载。
    let mut mounts = String::new();
    let limit = 2 * 1024 * 1024;
    let n = File::open("/proc/self/mounts")
        .ok()?
        .take(limit)
        .read_to_string(&mut mounts)
        .ok()?;
    if n == limit as usize {
        return None;
    }
    source.read(
        |slot| linux_mounted_root(&mounts, slot),
        |path, optical| local_mounts(&mounts, path, optical),
    )
}

#[cfg(any(target_os = "linux", test))]
fn local_mounts(mounts: &str, path: &Path, optical: bool) -> bool {
    use blushift_core::linux_sys::unescape_proc_mount_field;
    const LOCAL: &[&str] = &[
        "ext2", "ext3", "ext4", "xfs", "btrfs", "zfs", "f2fs", "bcachefs", "exfat", "vfat", "ntfs",
        "ntfs3", "tmpfs", "ramfs", "overlay", "squashfs", "erofs", "udf", "iso9660",
    ];

    if ["/dev", "/proc", "/sys"]
        .iter()
        .any(|dir| path.starts_with(dir))
    {
        return false;
    }
    let mut found = false;
    for line in mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(source), Some(point), Some(kind)) = (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        let point = PathBuf::from(unescape_proc_mount_field(point));
        if path.starts_with(&point) {
            let local = LOCAL.contains(&kind) || (kind == "fuseblk" && source.starts_with("/dev/"));
            if !local
                || source.starts_with("//")
                || source.starts_with(r"\\")
                || (!optical && source.starts_with("/dev/sr"))
            {
                return false;
            }
            if !optical {
                found = true;
            } else if path == point {
                // 同一路径被别的挂载覆盖时，不尝试判断哪一层仍可见。
                if found || !matches!(kind, "udf" | "iso9660") || !source.starts_with("/dev/sr") {
                    return false;
                }
                found = true;
            }
        } else if point.starts_with(path) {
            return false;
        }
    }
    found
}

#[cfg(not(any(windows, target_os = "linux")))]
fn device_matches(_: &str, _: char) -> bool {
    false
}
#[cfg(not(any(windows, target_os = "linux")))]
fn read_source(_: Source<'_>) -> Option<Vec<DiscLabel>> {
    None
}

fn redirected(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_OR_OFFLINE: u32 = 0x0400 | 0x1000;
        const RECALL_ON_OPEN_OR_DATA_ACCESS: u32 = 0x0004_0000 | 0x0040_0000;
        meta.file_attributes() & (REPARSE_OR_OFFLINE | RECALL_ON_OPEN_OR_DATA_ACCESS) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[cfg(target_os = "linux")]
fn fd_path(file: &File) -> PathBuf {
    use std::os::fd::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_plain(path: &Path, directory: bool) -> io::Result<File> {
    let check = |meta: Metadata| {
        let expected = if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        };
        if !expected || redirected(&meta) {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(())
    };
    check(fs::symlink_metadata(path)?)?;
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_NO_RECALL: u32 = 0x0010_0000;
        const FILE_SHARE_READ_WRITE: u32 = 3;
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL;
        if directory {
            flags |= FILE_FLAG_BACKUP_SEMANTICS;
            options.share_mode(FILE_SHARE_READ_WRITE);
        }
        options.custom_flags(flags);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        const O_PATH: i32 = 0o10000000;
        // 先只取路径句柄。即使检查后有人把文件换成设备或 FIFO，也不会打开其数据流。
        options.custom_flags(O_NOFOLLOW | O_PATH);
    }
    let file = options.open(path)?;
    check(file.metadata()?)?;
    #[cfg(target_os = "linux")]
    if !directory {
        return File::open(fd_path(&file));
    }
    Ok(file)
}

// 从根逐级打开，保留句柄直到读完。Windows 禁止重命名已检查的父目录，
// Linux 以已经验证的目录 fd 为基准，避免按原路径再次解析可替换的父目录。
#[derive(Default)]
struct Directory {
    path: PathBuf,
    handles: Vec<File>,
}

impl Directory {
    fn open(root: &Path) -> Option<Self> {
        let mut dir = Self::default();
        for part in root.components() {
            match part {
                Component::Prefix(_) => dir.path.push(part),
                Component::RootDir | Component::Normal(_) => dir.enter(dir.path.join(part)).ok()?,
                _ => return None,
            }
        }
        Some(dir)
    }

    fn enter(&mut self, path: PathBuf) -> io::Result<()> {
        let handle = open_plain(&path, true)?;
        #[cfg(target_os = "linux")]
        let path = fd_path(&handle);
        self.path = path;
        self.handles.push(handle);
        Ok(())
    }
}

fn read_directory(root: &Path, allow_bdmv: bool) -> Option<Vec<DiscLabel>> {
    let mut dir = Directory::open(root)?;
    let bdmv = allow_bdmv
        && root
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("BDMV"));
    for name in ["BDMV", "META", "DL"].into_iter().skip(usize::from(bdmv)) {
        match dir.enter(dir.path.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                dir.enter(dir.path.join(name.to_ascii_lowercase())).ok()?;
            }
            Err(_) => return None,
        }
    }
    // 只列出 DL 的第一层，先按严格文件名筛选，再接触文件。
    let entries = fs::read_dir(&dir.path)
        .ok()?
        .take(MAX_ENTRIES + 1)
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.file_name().into_string().ok()?, entry.path()))
        });
    collect_labels(entries, |path| {
        let file = open_plain(&path, false).ok()?;
        let size = file.metadata().ok()?.len();
        if !(1..=MAX_XML as u64).contains(&size) {
            return None;
        }
        let mut bytes = Vec::with_capacity(size as usize);
        file.take(size + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() == size as usize).then_some(bytes)
    })
}

// atlas-udf 仅在进程内解析镜像。复用已校验的只读句柄，限制包含描述符和目录在内
// 的总读取量，避免按路径重开镜像，也不调用操作系统挂载工具。
struct Image {
    size: u64,
    reader: Mutex<(File, usize)>,
}

impl atlas_fs_core::io::block::BlockSource for Image {
    fn len(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        512
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> atlas_fs_core::error::Result<()> {
        use atlas_fs_core::error::{Error, IoContext};
        atlas_fs_core::io::block::check_range(offset, buf.len(), self.size)?;
        if buf.is_empty() {
            return Ok(());
        }
        let len = buf.len() as u64;
        let failure = |error| Error::io(IoContext::Read { offset, len }, error);
        let mut reader = self.reader.lock().unwrap_or_else(|e| e.into_inner());
        let (file, remaining) = &mut *reader;
        // 短读也至少计入一个扇区，防止大量微小请求。
        let cost = buf.len().max(2048);
        let Some(left) = remaining.checked_sub(cost) else {
            return Err(failure(io::Error::other("BDMT image read limit")));
        };
        *remaining = left;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(buf))
            .map_err(failure)
    }
}

fn read_image(file: File) -> Option<Vec<DiscLabel>> {
    use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeKind};

    let image = Image {
        size: file.metadata().ok()?.len(),
        reader: Mutex::new((file, MAX_IMAGE_READ)),
    };
    let fs = atlas_udf::mount(Arc::new(image)).ok()?;
    let entries = |dir| {
        let mut batch = DirBatch::new();
        let result = fs
            .read_dir(dir)
            .ok()?
            .next_batch(&mut batch, MAX_ENTRIES + 1)
            .ok()?;
        (result == DirProgress::Done).then_some(batch)
    };
    let mut parent = fs.root();
    for name in ["BDMV", "META", "DL"] {
        let batch = entries(parent)?;
        let mut matching = batch
            .iter()
            .filter(|entry| entry.name.eq_ignore_ascii_case(name));
        let child = matching.next()?;
        if child.kind != NodeKind::Directory || matching.next().is_some() {
            return None;
        }
        parent = child.node;
    }
    let batch = entries(parent)?;
    let files = batch
        .iter()
        .filter(|entry| entry.kind == NodeKind::File)
        .map(|entry| (entry.name.to_owned(), entry.node));
    collect_labels(files, |node| {
        if !udf::is_file(&fs, node).ok()?
            || !(1..=MAX_XML as u64).contains(&udf::data_size(&fs, node).ok()?)
        {
            return None;
        }
        udf::read_prefix(&fs, node, MAX_XML).ok()
    })
}

// ISO 639-2/B 和 /T（含 chi/zho、fre/fra 等双代码）。不把任意三个字母
// 或本地保留区 qaa–qtz 当成已标识的语言，也不把书目代码改成另一种拼写。
const ISO_639_2: &str = "
aar abk ace ach ada ady afa afh afr ain aka akk alb ale alg alt amh ang anp apa ara arc arg
arm arn arp art arw asm ast ath aus ava ave awa aym aze bad bai bak bal bam ban baq bas bat
bej bel bem ben ber bho bih bik bin bis bla bnt bod bos bra bre btk bua bug bul bur byn cad
cai car cat cau ceb cel ces cha chb che chg chi chk chm chn cho chp chr chu chv chy cmc cnr
cop cor cos cpe cpf cpp cre crh crp csb cus cym cze dak dan dar day del den deu dgr din div
doi dra dsb dua dum dut dyu dzo efi egy eka ell elx eng enm epo est eus ewe ewo fan fao fas
fat fij fil fin fiu fon fra fre frm fro frr frs fry ful fur gaa gay gba gem geo ger gez gil
gla gle glg glv gmh goh gon gor got grb grc gre grn gsw guj gwi hai hat hau haw heb her hil
him hin hit hmn hmo hrv hsb hun hup hye iba ibo ice ido iii ijo iku ile ilo ina inc ind ine
inh ipk ira iro isl ita jav jbo jpn jpr jrb kaa kab kac kal kam kan kar kas kat kau kaw kaz
kbd kha khi khm kho kik kin kir kmb kok kom kon kor kos kpe krc krl kro kru kua kum kur kut
lad lah lam lao lat lav lez lim lin lit lol loz ltz lua lub lug lui lun luo lus mac mad mag
mah mai mak mal man mao map mar mas may mdf mdr men mga mic min mis mkd mkh mlg mlt mnc mni
mno moh mon mos mri msa mul mun mus mwl mwr mya myn myv nah nai nap nau nav nbl nde ndo nds
nep new nia nic niu nld nno nob nog non nor nqo nso nub nwc nya nym nyn nyo nzi oci oji ori
orm osa oss ota oto paa pag pal pam pan pap pau peo per phi phn pli pol pon por pra pro pus
que raj rap rar roa roh rom ron rum run rup rus sad sag sah sai sal sam san sas sat scn sco
sel sem sga sgn shn sid sin sio sit sla slk slo slv sma sme smi smj smn smo sms sna snd snk
sog som son sot spa sqi srd srn srp srr ssa ssw suk sun sus sux swa swe syc syr tah tai tam
tat tel tem ter tet tgk tgl tha tib tig tir tiv tkl tlh tli tmh tog ton tpi tsi tsn tso tuk
tum tup tur tut tvl twi tyv udm uga uig ukr umb und urd uzb vai ven vie vol vot wak wal war
was wel wen wln wol xal xho yao yap yid yor ypk zap zbl zen zgh zha zho znd zul zun zxx zza
";

fn language(filename: &str) -> Option<String> {
    let name = filename.to_ascii_lowercase();
    let code = name.strip_prefix("bdmt_")?.strip_suffix(".xml")?;
    (code.len() == 3 && ISO_639_2.split_ascii_whitespace().any(|lang| lang == code))
        .then(|| code.to_owned())
}

fn collect_labels<T>(
    entries: impl Iterator<Item = (String, T)>,
    read: impl Fn(T) -> Option<Vec<u8>>,
) -> Option<Vec<DiscLabel>> {
    let mut files = BTreeMap::new();
    for (i, (filename, entry)) in entries.enumerate() {
        if i >= MAX_ENTRIES {
            return None;
        }
        if let Some(lang) = language(&filename) {
            // 同一语言有多个大小写变体时没有明确依据选择其中之一。
            files
                .entry(lang)
                .and_modify(|file| *file = None)
                .or_insert(Some(entry));
        }
    }
    Some(
        files
            .into_iter()
            .take(MAX_LABELS)
            .filter_map(|(lang, file)| parse_xml(lang, &read(file?)?))
            .collect(),
    )
}

fn decode(bytes: &[u8]) -> Option<Cow<'_, str>> {
    if bytes.len() > MAX_XML {
        return None;
    }
    let to_word = match bytes {
        [0xff, 0xfe, ..] => u16::from_le_bytes,
        [0xfe, 0xff, ..] => u16::from_be_bytes,
        _ => return std::str::from_utf8(bytes).ok().map(Cow::Borrowed),
    };
    let mut chunks = bytes[2..].chunks_exact(2);
    let words: Vec<_> = chunks
        .by_ref()
        .map(|pair| to_word([pair[0], pair[1]]))
        .collect();
    if !chunks.remainder().is_empty() {
        return None;
    }
    String::from_utf16(&words).ok().map(Cow::Owned)
}

const DISCINFO: &str = "urn:BDA:bdmv;discinfo";
const DISCLIB: &str = "urn:BDA:bdmv;disclib";

fn unique_child<'a, 'input>(parent: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    let mut nodes = parent
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == name);
    let node = nodes.next()?;
    if nodes.next().is_some() {
        return None;
    }
    let ns = node.tag_name().namespace();
    let valid = if name == "discinfo" {
        ns == Some(DISCINFO) || (ns.is_none() && parent.tag_name().namespace().is_none())
    } else {
        ns == parent.tag_name().namespace()
    };
    valid.then_some(node)
}

fn text_field(parent: Node<'_, '_>, name: &str) -> Option<String> {
    let node = unique_child(parent, name)?;
    let mut text = String::new();
    for part in node.children() {
        if part.is_text() {
            text.push_str(part.text()?);
        } else if !part.is_comment() {
            return None;
        }
    }
    Some(text.trim().to_owned())
}

fn disc_count(title: Node<'_, '_>, name: &str) -> Option<u32> {
    let field = text_field(title, name)?;
    if !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    field.parse().ok().filter(|n| *n > 0)
}

fn safe_name(name: &str) -> bool {
    // 路径、网址和换向控制符不能成为对外片名。保留 Fate/stay night 等普通斜线。
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && !name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        && !name.contains('\\')
        && !name.contains(":/")
        && !name.contains("../")
        && !name
            .split(|c: char| c.is_whitespace() || "([\"'<{=「（".contains(c))
            .any(|word| {
                (word.starts_with('/') && word.len() > 1)
                    || word.starts_with("./")
                    || word.starts_with("~/")
            })
}

fn parse_xml(language: String, bytes: &[u8]) -> Option<DiscLabel> {
    let xml = decode(bytes)?;
    let doc = Document::parse_with_options(
        &xml,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 4096,
            entity_resolver: None,
        },
    )
    .ok()?;
    // 只认 discinfo/title/name，不读封面 href、organization 或 TOC 的 titleName。
    let root = doc.root_element();
    let info = match (root.tag_name().name(), root.tag_name().namespace()) {
        ("disclib", Some(DISCLIB) | None) => unique_child(root, "discinfo")?,
        ("discinfo", Some(DISCINFO) | None) => root,
        _ => return None,
    };
    let title = unique_child(info, "title")?;
    let name = text_field(title, "name")?.replace(['\r', '\n', '\t'], " ");
    if !safe_name(&name) {
        return None;
    }
    let number = disc_count(title, "setNumber");
    let total = disc_count(title, "numSets");
    let (number, total) = match (number, total) {
        (Some(n), Some(t)) if n > t => (None, None),
        pair => pair,
    };
    Some(DiscLabel {
        language,
        name,
        number,
        total,
    })
}

#[cfg(test)]
mod tests;
