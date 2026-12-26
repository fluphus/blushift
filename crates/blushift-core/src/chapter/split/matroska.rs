//! Read just enough Matroska to match mkvmerge's split boundaries and keep native
//! subtitle packets. No signature searches, SeekHead indirection or media decoding.
//! All offsets are checked against the containing element, including skipped data.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::{cancelled, coded, codes, truehd};

pub(super) mod chapter_edges;
mod preroll;
pub(super) use preroll::preroll_span;

const EBML: u32 = 0x1a45dfa3;
const SEGMENT: u32 = 0x18538067;
const CLUSTER: u32 = 0x1f43b675;
const TRACKS: u32 = 0x1654ae6b;
const INFO: u32 = 0x1549a966;
const MAX_TRACK_BYTES: u64 = 16 << 20;
const MAX_PACKET: u64 = 8 << 20;
const MAX_PACKETS: usize = 1_000_000;
const MAX_ANCHORS: usize = 2_000_000;
const MAX_METADATA: usize = 32_768;

pub(super) fn invalid(reason: impl std::fmt::Display) -> String {
    coded(
        codes::MKV_SPLIT_TIMELINE_FAILED,
        format!("无法确认 MKV 时间轴：{reason}"),
    )
}

#[derive(Clone, Copy, Debug)]
struct Element {
    id: u32,
    data: u64,
    end: u64,
    open: bool,
}

fn vint(
    first: u8,
    id: bool,
    mut byte: impl FnMut() -> Result<u8, String>,
) -> Result<(u64, bool), String> {
    let n = first.leading_zeros();
    if n > 7 || (id && n > 3) {
        return Err(invalid("无效的 EBML 编号或长度"));
    }
    let mut value = u64::from(if id { first } else { first & (0x7f >> n) });
    for _ in 0..n {
        value = (value << 8) | u64::from(byte()?);
    }
    Ok((value, !id && value == (1u64 << (7 * (n + 1))) - 1))
}

/// Small in-memory fields (Info, Tracks, Block additions).
pub(super) struct Fields<'a> {
    rest: &'a [u8],
    left: usize,
}

impl<'a> Fields<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self {
            rest: data,
            left: MAX_METADATA,
        }
    }
    fn number(&mut self, id: bool) -> Result<u64, String> {
        let mut next = || {
            let (&byte, tail) = self
                .rest
                .split_first()
                .ok_or_else(|| invalid("元数据被截断"))?;
            self.rest = tail;
            Ok(byte)
        };
        let (value, open) = vint(next()?, id, next)?;
        if open {
            return Err(invalid("元数据长度不明"));
        }
        Ok(value)
    }
    pub(super) fn next(&mut self) -> Result<Option<(u32, &'a [u8])>, String> {
        if self.rest.is_empty() {
            return Ok(None);
        }
        self.left = self
            .left
            .checked_sub(1)
            .ok_or_else(|| invalid("元数据过多"))?;
        let id = self.number(true)? as u32;
        let len = usize::try_from(self.number(false)?).map_err(invalid)?;
        let (value, rest) = self
            .rest
            .split_at_checked(len)
            .ok_or_else(|| invalid("元数据越界"))?;
        self.rest = rest;
        Ok(Some((id, value)))
    }
    fn find(mut self, field: u32) -> Result<Option<&'a [u8]>, String> {
        while let Some((id, data)) = self.next()? {
            if id == field {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }
    fn uint(self, field: u32, default: u64) -> Result<u64, String> {
        self.find(field)?.map(unsigned).unwrap_or(Ok(default))
    }
}

fn unsigned(data: &[u8]) -> Result<u64, String> {
    if data.len() > 8 {
        return Err(invalid("无效的整数长度"));
    }
    Ok(data.iter().fold(0, |v, &b| (v << 8) | u64::from(b)))
}

fn text(data: &[u8]) -> Result<String, String> {
    if data.len() > 8192 {
        return Err(invalid("轨道名称或标识过长"));
    }
    let s = std::str::from_utf8(data)
        .map_err(invalid)?
        .trim_end_matches('\0');
    if s.contains('\0') {
        return Err(invalid("轨道信息含零字符"));
    }
    Ok(s.to_owned())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum Compression {
    #[default]
    Plain,
    Zlib,
    Stripped(Vec<u8>),
    Unsupported,
}

fn compression(data: &[u8]) -> Result<Compression, String> {
    let mut fields = Fields::new(data);
    let mut result = None;
    while let Some((id, enc)) = fields.next()? {
        if id != 0x6240 {
            continue;
        }
        if result.is_some()
            || Fields::new(enc).uint(0x5032, 1)? != 1
            || Fields::new(enc).uint(0x5033, 0)? != 0
        {
            return Ok(Compression::Unsupported);
        }
        let Some(cfg) = Fields::new(enc).find(0x5034)? else {
            return Ok(Compression::Unsupported);
        };
        result = Some(match Fields::new(cfg).uint(0x4254, 0)? {
            0 => Compression::Zlib,
            3 => Compression::Stripped(Fields::new(cfg).find(0x4255)?.unwrap_or_default().to_vec()),
            _ => Compression::Unsupported,
        });
    }
    Ok(result.unwrap_or(Compression::Unsupported))
}

pub(super) const FLAGS: [(u32, &str, bool); 8] = [
    (0xb9, "--track-enabled-flag", true),
    (0x88, "--default-track-flag", true),
    (0x55aa, "--forced-display-flag", false),
    (0x55ab, "--hearing-impaired-flag", false),
    (0x55ac, "--visual-impaired-flag", false),
    (0x55ad, "--text-descriptions-flag", false),
    (0x55ae, "--original-flag", false),
    (0x55af, "--commentary-flag", false),
];

/// mkvextract discards the container timestamps. Check them against the
/// unbroken FLAC sample clock before extracting, so gaps or edits cannot
/// silently move the second half of the soundtrack.
#[derive(Debug)]
struct FlacClock {
    rate: u32,
    block_size: Option<u16>,
}

impl FlacClock {
    fn parse(entry: &[u8]) -> Result<Self, String> {
        let private = Fields::new(entry).find(0x63a2)?.unwrap_or_default();
        let bytes = private
            .first_chunk::<42>()
            .ok_or_else(|| invalid("FLAC 缺少采样信息"))?;
        let info = super::audio::StreamInfo::parse(bytes)?;
        Ok(Self {
            rate: info.rate,
            block_size: info.fixed_block,
        })
    }

    fn check(&self, origin: u64, samples: u64, timestamp: u64, scale: u64) -> Result<(), String> {
        let ns = u128::from(samples) * 1_000_000_000 / u128::from(self.rate);
        let expected = u128::from(origin) + ns;
        // Both the initial offset and the current PTS may have been rounded.
        let tolerance = scale.saturating_mul(2).clamp(1_000_000, 5_000_000);
        if expected.abs_diff(u128::from(timestamp)) > u128::from(tolerance) {
            return Err(invalid("FLAC 音轨存在跳时或变速，无法按原时间轴无损拆分"));
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct Track {
    pub id: usize,
    pub number: u64,
    pub uid: u64,
    pub kind: u64,
    pub codec: String,
    pub language: String,
    pub name: String,
    pub flags: [bool; 8],
    pub default_ns: u64,
    pub delay: u64,
    pub unusual_timing: bool,
    pub compression: Compression,
    flac_clock: Option<FlacClock>,
    pub entry: Vec<u8>,
}

impl Track {
    fn parse(id: usize, data: &[u8]) -> Result<Self, String> {
        let mut t = Self {
            id,
            language: "eng".into(),
            flags: FLAGS.map(|(_, _, value)| value),
            ..Self::default()
        };
        let mut ietf = None;
        let mut fields = Fields::new(data);
        while let Some((id, raw)) = fields.next()? {
            match id {
                0xd7 => t.number = unsigned(raw)?,
                0x73c5 => t.uid = unsigned(raw)?,
                0x83 => t.kind = unsigned(raw)?,
                0x86 => t.codec = text(raw)?,
                0x536e => t.name = text(raw)?,
                0x22b59c => t.language = text(raw)?,
                0x22b59d => ietf = Some(text(raw)?),
                0x23e383 => t.default_ns = unsigned(raw)?,
                0x56aa => t.delay = unsigned(raw)?,
                0x23314f => {
                    t.unusual_timing |= raw != 1f32.to_be_bytes() && raw != 1f64.to_be_bytes()
                }
                0x537f => t.unusual_timing |= unsigned(raw)? != 0,
                0x6d80 => t.compression = compression(raw)?,
                _ => {
                    if let Some(i) = FLAGS.iter().position(|(key, _, _)| *key == id) {
                        t.flags[i] = unsigned(raw)? != 0;
                    }
                }
            }
        }
        if let Some(lang) = ietf.filter(|v| !v.is_empty()) {
            t.language = lang
        }
        if t.number == 0 || t.number >= (1 << 56) - 1 || t.codec.is_empty() || t.kind == 0 {
            return Err(invalid("轨道头缺少编号、类型或编码"));
        }
        if t.flac() {
            t.flac_clock = Some(FlacClock::parse(data)?);
        }
        if t.kind == 17 || t.true_hd() {
            t.entry = data.to_owned()
        }
        Ok(t)
    }
    pub fn flac(&self) -> bool {
        self.kind == 2 && self.codec == "A_FLAC"
    }
    pub fn mlp(&self) -> bool {
        self.kind == 2 && matches!(self.codec.as_str(), "A_TRUEHD" | "A_MLP")
    }
    pub fn true_hd(&self) -> bool {
        self.kind == 2 && self.codec == "A_TRUEHD"
    }
    pub fn pgs(&self) -> bool {
        self.codec == "S_HDMV/PGS"
    }
    pub fn subtitle(&self) -> bool {
        self.kind == 17
            && matches!(
                self.codec.as_str(),
                "S_TEXT/UTF8"
                    | "S_TEXT/ASS"
                    | "S_TEXT/SSA"
                    | "S_ASS"
                    | "S_SSA"
                    | "S_TEXT/WEBVTT"
                    | "S_HDMV/PGS"
            )
    }
}

#[derive(Default)]
pub(super) struct Header {
    pub tracks: Vec<Track>,
    pub scale: u64,
    segment_end: u64,
    clusters: u64,
    chapters: Option<Element>,
    protected_chapters: bool,
}

struct Reader {
    file: BufReader<File>,
    pos: u64,
}

impl Reader {
    fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(invalid)?;
        Ok(Self {
            file: BufReader::with_capacity(32 * 1024, file),
            pos: 0,
        })
    }
    fn seek(&mut self, pos: u64) -> Result<(), String> {
        if self.pos != pos {
            if let Some(delta) = pos.checked_sub(self.pos).filter(|&n| n < 32768) {
                self.file.seek_relative(delta as i64).map_err(invalid)?;
            } else {
                self.file.seek(SeekFrom::Start(pos)).map_err(invalid)?;
            }
            self.pos = pos;
        }
        Ok(())
    }
    fn byte(&mut self, end: u64) -> Result<u8, String> {
        if self.pos >= end {
            return Err(invalid("元素被截断"));
        }
        let mut b = [0u8; 1];
        self.file.read_exact(&mut b).map_err(invalid)?;
        self.pos += 1;
        Ok(b[0])
    }
    fn num(&mut self, end: u64, id: bool) -> Result<(u64, bool), String> {
        vint(self.byte(end)?, id, || self.byte(end))
    }
    fn element(&mut self, end: u64) -> Result<Element, String> {
        let id = self.num(end, true)?.0 as u32;
        let (size, open) = self.num(end, false)?;
        let data = self.pos;
        let bound = if open && matches!(id, SEGMENT | CLUSTER) {
            end
        } else if open || size > end - data {
            return Err(invalid("元素超出文件或父级范围"));
        } else {
            data + size
        };
        Ok(Element {
            id,
            data,
            end: bound,
            open,
        })
    }
    fn uint(&mut self, e: Element) -> Result<u64, String> {
        if e.end - e.data > 8 {
            return Err(invalid("时间戳过长"));
        }
        let mut value = 0;
        while self.pos < e.end {
            value = (value << 8) | u64::from(self.byte(e.end)?)
        }
        Ok(value)
    }
    fn bytes(&mut self, e: Element, limit: u64) -> Result<Vec<u8>, String> {
        if e.end - e.data > limit {
            return Err(invalid("轨道元数据过大"));
        }
        self.seek(e.data)?;
        let mut data = vec![0; (e.end - e.data) as usize];
        self.file.read_exact(&mut data).map_err(invalid)?;
        self.pos = e.end;
        Ok(data)
    }
}

pub(super) fn parse_tracks(data: &[u8]) -> Result<Vec<Track>, String> {
    if data.len() > MAX_TRACK_BYTES as usize {
        return Err(invalid("轨道表过大"));
    }
    let mut tracks: Vec<Track> = Vec::new();
    let mut fields = Fields::new(data);
    while let Some((id, entry)) = fields.next()? {
        if id != 0xae {
            continue;
        }
        let t = Track::parse(tracks.len(), entry)?;
        if tracks.len() >= 256 || tracks.iter().any(|other| other.number == t.number) {
            return Err(invalid("轨道过多或编号重复"));
        }
        tracks.push(t);
    }
    if tracks.is_empty() {
        return Err(invalid("轨道表为空"));
    }
    Ok(tracks)
}

pub(super) fn header(path: &Path) -> Result<Header, String> {
    let mut r = Reader::open(path)?;
    let size = r.file.get_ref().metadata().map_err(invalid)?.len();
    let mut h = Header {
        scale: 1_000_000,
        ..Header::default()
    };
    // Leave non-Matroska and legacy test inputs to mkvmerge's existing diagnostics.
    let mut signature = [0; 4];
    if size < 4 {
        return Ok(h);
    }
    r.file.read_exact(&mut signature).map_err(invalid)?;
    r.pos = 4;
    if u32::from_be_bytes(signature) != EBML {
        return Ok(h);
    }
    r.seek(0)?;
    let mut bound = size;
    for _ in 0..MAX_METADATA {
        if r.pos == bound {
            break;
        }
        let start = r.pos;
        let e = r.element(bound)?;
        match e.id {
            SEGMENT if h.segment_end == 0 => {
                h.segment_end = e.end;
                bound = e.end;
                continue;
            }
            0x1043a770 if h.segment_end != 0 => {
                h.protected_chapters |= h.chapters.replace(e).is_some();
            }
            0xbf if h.segment_end != 0 => h.protected_chapters = true,
            INFO if h.segment_end != 0 => {
                let info = r.bytes(e, 1024 * 1024)?;
                h.scale = Fields::new(&info).uint(0x2ad7b1, 1_000_000)?;
                if h.scale == 0 {
                    return Err(invalid("无效的时间戳精度"));
                }
            }
            TRACKS if h.segment_end != 0 => {
                if !h.tracks.is_empty() {
                    return Err(invalid("重复的轨道表"));
                }
                let tracks = r.bytes(e, MAX_TRACK_BYTES)?;
                h.tracks = parse_tracks(&tracks)?;
                if h.clusters != 0 {
                    break;
                }
            }
            CLUSTER if h.segment_end != 0 => {
                if h.clusters == 0 {
                    h.clusters = start;
                }
                if !h.tracks.is_empty() {
                    break;
                }
            }
            _ => {}
        }
        r.seek(e.end)?;
    }
    Ok(h)
}

#[derive(Debug, Default)]
pub(super) struct Stats {
    pub first: Option<u64>,
    pub end: u64,
    pub frames: u64,
    pub packets: Vec<PacketRef>,
}

#[derive(Debug)]
pub(super) struct PacketRef {
    pub start: u64,
    pub duration: Option<u64>,
    offset: u64,
    len: u32,
    extra: Option<Element>,
}

#[cfg(test)]
impl PacketRef {
    pub(super) fn cue(start: u64, duration: Option<u64>) -> Self {
        Self {
            start,
            duration,
            offset: 0,
            len: 0,
            extra: None,
        }
    }
}

pub(super) struct Index {
    pub scale: u64,
    pub tracks: Vec<Stats>,
    // Keyframe timestamp and its zero-based position, in decode order.
    pub keys: Vec<(u64, u64)>,
    pub anchor: Option<usize>,
}

impl Index {
    pub fn anchor_frames(&self) -> u64 {
        self.anchor.map_or(0, |id| self.tracks[id].frames)
    }
}

#[derive(Default)]
struct Block {
    data: Option<Element>,
    duration: Option<u64>,
    reference: bool,
    extra: Option<Element>,
    padding: Option<i64>,
}

impl Reader {
    /// For variable-sized FLAC, the first frame of each block carries
    /// an absolute sample number (RFC 9639 §9.1). Skip lace sizes only.
    fn variable_sample(&mut self, end: u64, flags: u8, frames: u64) -> Result<u64, String> {
        let limit = end.min(self.pos.saturating_add(64 * 1024));
        for _ in 1..frames {
            match flags & 6 {
                2 => while self.byte(limit)? == 255 {},
                6 => {
                    self.num(limit, false)?;
                }
                _ => break,
            }
        }
        if self.byte(limit)? != 0xff || self.byte(limit)? != 0xf9 {
            return Err(invalid("无法确认可变长度 FLAC 的采样位置"));
        }
        self.byte(limit)?;
        self.byte(limit)?;
        let first = self.byte(limit)?;
        let count = first.leading_ones();
        if count == 0 {
            return Ok(u64::from(first));
        }
        if !(2..=7).contains(&count) {
            return Err(invalid("FLAC 采样编号无效"));
        }
        let mut sample = u64::from(first & (0x7f >> count));
        for _ in 1..count {
            let byte = self.byte(limit)?;
            if byte & 0xc0 != 0x80 {
                return Err(invalid("FLAC 采样编号被截断"));
            }
            sample = (sample << 6) | u64::from(byte & 63);
        }
        Ok(sample)
    }

    fn block(&mut self, e: Element) -> Result<Block, String> {
        if e.id == 0xa3 {
            return Ok(Block {
                data: Some(e),
                ..Block::default()
            });
        }
        let mut group = Block::default();
        let mut left = MAX_METADATA;
        while self.pos < e.end {
            left = left.checked_sub(1).ok_or_else(|| invalid("块组元素过多"))?;
            let part = self.element(e.end)?;
            match part.id {
                0xa1 => {
                    if group.data.replace(part).is_some() {
                        return Err(invalid("块组重复"));
                    }
                }
                0x9b => group.duration = Some(self.uint(part)?),
                0xfb => group.reference = true,
                0x75a1 => group.extra = Some(part),
                0x75a2 => {
                    if group.padding.is_some() {
                        return Err(invalid("块组包含重复的 DiscardPadding"));
                    }
                    let bits = 8 * (part.end - part.data);
                    let value = self.uint(part)?;
                    group.padding = Some(if bits == 0 {
                        0
                    } else {
                        ((value << (64 - bits)) as i64) >> (64 - bits)
                    });
                }
                _ => {}
            }
            self.seek(part.end)?;
        }
        Ok(group)
    }
}

pub(super) fn scan(
    path: &Path,
    h: &Header,
    cancel: &AtomicBool,
    progress: impl FnMut(u8),
) -> Result<Index, String> {
    scan_with(path, h, cancel, progress, truehd::Scan::Off)
}

pub(super) fn scan_with(
    path: &Path,
    h: &Header,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u8),
    mut audio: truehd::Scan<'_, '_>,
) -> Result<Index, String> {
    if h.clusters == 0 {
        return Err(invalid("没有媒体块"));
    }
    let mut r = Reader::open(path)?;
    let mut index = Index {
        scale: h.scale,
        tracks: h.tracks.iter().map(|_| Stats::default()).collect(),
        keys: Vec::new(),
        anchor: h.tracks.iter().position(|t| t.kind == 1),
    };
    let numbers: std::collections::BTreeMap<_, _> =
        h.tracks.iter().map(|t| (t.number, t.id)).collect();
    r.seek(h.clusters)?;
    let mut packets = 0usize;
    let mut last_percent = 0;
    let mut elements = 0usize;
    let mut audio_buffer = Vec::new();
    while r.pos < h.segment_end {
        cancelled(cancel)?;
        let percent = ((r.pos as u128 * 100) / h.segment_end as u128) as u8;
        if percent != last_percent {
            progress(percent);
            last_percent = percent;
        }
        let cluster = r.element(h.segment_end)?;
        if cluster.id != CLUSTER {
            r.seek(cluster.end)?;
            continue;
        }
        let mut ticks = None;
        while r.pos < cluster.end {
            elements += 1;
            if elements % 1024 == 0 {
                cancelled(cancel)?;
            }
            let pos = r.pos;
            let e = r.element(cluster.end)?;
            if cluster.open
                && matches!(
                    e.id,
                    CLUSTER
                        | TRACKS
                        | INFO
                        | 0x1c53bb6b
                        | 0x1043a770
                        | 0x1254c367
                        | 0x114d9b74
                        | 0x1941a469
                )
            {
                r.seek(pos)?;
                break;
            }
            if e.id == 0xe7 {
                ticks = Some(r.uint(e)?);
            }
            if matches!(e.id, 0xa0 | 0xa3) {
                let group = r.block(e)?;
                let block = group.data.ok_or_else(|| invalid("块组缺少帧"))?;
                r.seek(block.data)?;
                let (number, reserved) = r.num(block.end, false)?;
                if reserved || number == 0 {
                    return Err(invalid("无效的块轨道编号"));
                }
                let id = *numbers
                    .get(&number)
                    .ok_or_else(|| invalid("块轨道编号不存在"))?;
                let track = &h.tracks[id];
                let stats = &mut index.tracks[id];
                let delta = i16::from_be_bytes([r.byte(block.end)?, r.byte(block.end)?]);
                let flags = r.byte(block.end)?;
                let laced = flags & 0x06 != 0;
                let frames = if laced {
                    1 + u64::from(r.byte(block.end)?)
                } else {
                    1
                };
                let base = ticks.ok_or_else(|| invalid("媒体簇缺少时间戳"))?;
                let timestamp = base
                    .checked_add_signed(i64::from(delta))
                    .and_then(|n| n.checked_mul(h.scale))
                    .ok_or_else(|| invalid("帧时间戳超出范围"))?;
                if let Some(clock) = &track.flac_clock {
                    let samples = match clock.block_size {
                        Some(size) => stats
                            .frames
                            .checked_mul(u64::from(size))
                            .ok_or_else(|| invalid("FLAC 采样位置溢出"))?,
                        None => r.variable_sample(block.end, flags, frames)?,
                    };
                    clock.check(
                        stats.first.unwrap_or(timestamp),
                        samples,
                        timestamp,
                        h.scale,
                    )?;
                }
                let duration = match group.duration {
                    Some(n) => Some(
                        n.checked_mul(h.scale)
                            .ok_or_else(|| invalid("帧时长超出范围"))?,
                    ),
                    None if track.default_ns > 0 => Some(
                        track
                            .default_ns
                            .checked_mul(frames)
                            .ok_or_else(|| invalid("帧时长超出范围"))?,
                    ),
                    None => None,
                };
                let end = timestamp
                    .checked_add(duration.unwrap_or(0))
                    .ok_or_else(|| invalid("帧结束时间超出范围"))?;
                if Some(id) == index.anchor
                    && (if e.id == 0xa3 {
                        flags & 0x80 != 0
                    } else {
                        !group.reference
                    })
                {
                    if index.keys.len() >= MAX_ANCHORS {
                        return Err(invalid("关键帧过多"));
                    }
                    if index.keys.last().is_some_and(|&(ns, _)| ns > timestamp) {
                        return Err(invalid("视频关键帧时间倒退"));
                    }
                    index.keys.push((timestamp, stats.frames));
                    if let truehd::Scan::Locate(source) = &mut audio {
                        source.keyframe(timestamp)?;
                    }
                }
                if track.true_hd() && !matches!(audio, truehd::Scan::Off) {
                    if track.unusual_timing
                        || track.delay != 0
                        || (group.padding.unwrap_or(0) != 0
                            && matches!(audio, truehd::Scan::Locate(_)))
                        || group.extra.is_some()
                        || track.compression != Compression::Plain
                        || block.end - r.pos > MAX_PACKET
                    {
                        return Err(truehd::failure("轨道存在特殊计时、压缩或附加数据"));
                    }
                    // The lace count byte was already consumed above. Save only
                    // block locations on the source pass, never a whole track.
                    let entry = truehd::Block {
                        start: timestamp,
                        offset: r.pos,
                        len: (block.end - r.pos) as u32,
                        frames: frames as u16,
                        lacing: flags & 6,
                    };
                    match &mut audio {
                        truehd::Scan::Locate(source) => source.block(id, entry)?,
                        truehd::Scan::Check(audit) => {
                            audio_buffer.resize(entry.len as usize, 0);
                            r.file.read_exact(&mut audio_buffer).map_err(invalid)?;
                            r.pos = block.end;
                            audit.block(id, entry, &audio_buffer, group.padding.unwrap_or(0))?;
                        }
                        truehd::Scan::Off => unreachable!(),
                    }
                }
                if track.subtitle() {
                    packets += 1;
                    if packets > MAX_PACKETS
                        || laced
                        || block.end - r.pos > MAX_PACKET
                        || group.extra.is_some_and(|e| e.end - e.data > MAX_PACKET)
                    {
                        return Err(coded(
                            codes::MKV_SPLIT_SUBTITLE_FAILED,
                            "字幕轨超出安全读取范围或含不支持的合帧格式",
                        ));
                    }
                    stats.packets.push(PacketRef {
                        start: timestamp,
                        duration,
                        offset: r.pos,
                        len: (block.end - r.pos) as u32,
                        extra: group.extra,
                    });
                }
                if (track.flac() || track.subtitle() || index.anchor == Some(id))
                    && (track.unusual_timing || track.delay != 0 || group.padding.unwrap_or(0) != 0)
                {
                    return Err(invalid(format!(
                        "轨道 {} 使用特殊时间缩放、编解码延迟或裁尾，无法无损对齐",
                        id + 1
                    )));
                }
                stats.first = Some(stats.first.map_or(timestamp, |n| n.min(timestamp)));
                stats.end = stats.end.max(end);
                stats.frames += frames;
            }
            r.seek(e.end)?;
        }
    }
    Ok(index)
}

pub(super) struct PacketReader(Reader);
impl PacketReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        Reader::open(path).map(Self)
    }
    pub fn payload(&mut self, p: &PacketRef, compression: &Compression) -> Result<Vec<u8>, String> {
        let raw = self.0.bytes(
            Element {
                id: 0,
                data: p.offset,
                end: p.offset + u64::from(p.len),
                open: false,
            },
            MAX_PACKET,
        )?;
        let err = || {
            coded(
                codes::MKV_SPLIT_SUBTITLE_FAILED,
                "字幕压缩数据不完整、类型不支持或解压后过大",
            )
        };
        match compression {
            Compression::Plain => Ok(raw),
            Compression::Zlib => {
                miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&raw, MAX_PACKET as usize)
                    .map_err(|_| err())
            }
            Compression::Stripped(prefix) if prefix.len() + raw.len() <= MAX_PACKET as usize => {
                Ok([prefix.as_slice(), &raw].concat())
            }
            _ => Err(err()),
        }
    }
    pub fn extra(&mut self, p: &PacketRef) -> Result<Option<Vec<u8>>, String> {
        p.extra.map(|e| self.0.bytes(e, MAX_PACKET)).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::temp_root;
    use std::fs;

    fn file(tracks: &[u8], cluster: &[u8]) -> Vec<u8> {
        assert!(tracks.len() < 127 && cluster.len() < 127);
        [
            &[
                0x1a,
                0x45,
                0xdf,
                0xa3,
                0x80,
                0x18,
                0x53,
                0x80,
                0x67,
                0xff,
                0x16,
                0x54,
                0xae,
                0x6b,
                0x80 | tracks.len() as u8,
            ][..],
            tracks,
            &[0x1f, 0x43, 0xb6, 0x75, 0x80 | cluster.len() as u8],
            cluster,
        ]
        .concat()
    }

    const SUB: &[u8] = b"\xae\x93\xd7\x81\x09\x83\x81\x11\x86\x8bS_TEXT/UTF8";
    const VIDEO: &[u8] = b"\xae\x8d\xd7\x81\x05\x83\x81\x01\x86\x85V_VP8";

    #[test]
    fn table_is_bounded_and_maps_track_numbers_to_mkvmerge_ids() {
        let ids = super::super::split_track_ids_from_table(&[VIDEO, SUB].concat()).unwrap();
        assert_eq!(ids, (vec![], vec![1]));
        for broken in [
            vec![],
            SUB[1..].to_vec(),
            [SUB, SUB].concat(),
            SUB[..SUB.len() - 1].to_vec(),
            vec![0xae, 0xff],
        ] {
            assert!(parse_tracks(&broken).is_err());
        }
    }

    #[test]
    fn header_only_preview_skips_media_and_scan_obeys_block_boundaries() {
        let root = temp_root("split-read");
        let path = root.join("test.mkv");
        let tracks = [VIDEO, SUB].concat();
        let cluster = [
            0xe7, 0x81, 10, 0xa3, 0x85, 0x85, 0xff, 0xf6, 0x80, 0, 0xa3, 0x85, 0x85, 0x00, 0x1e, 0,
            0, 0xa0, 0x8a, 0xa1, 0x85, 0x89, 0, 1, 0, b'x', 0x9b, 0x81, 40,
        ];
        fs::write(&path, file(&tracks, &cluster)).unwrap();
        let h = header(&path).unwrap();
        assert_eq!(h.scale, 1_000_000);
        let index = scan(&path, &h, &AtomicBool::new(false), |_| {}).unwrap();
        assert_eq!(index.keys, [(0, 0)]);
        assert_eq!(index.anchor_frames(), 2);
        let p = &index.tracks[1].packets[0];
        assert_eq!((p.start, p.duration), (11_000_000, Some(40_000_000)));
        assert_eq!(
            PacketReader::open(&path)
                .unwrap()
                .payload(p, &Compression::Plain)
                .unwrap(),
            b"x"
        );
        let stopped = scan(&path, &h, &AtomicBool::new(true), |_| {})
            .err()
            .unwrap();
        assert!(stopped.starts_with("[MKV_SPLIT_CANCELLED]"));
        // Invalid relative timestamps, unknown track numbers and truncated block groups
        // affect execution, but do not make preview read any media packets.
        for (offset, byte) in [(7, 0xf5), (5, 0x81), (20, 0x92)] {
            let mut bad = cluster;
            bad[offset] = byte;
            fs::write(&path, file(&tracks, &bad)).unwrap();
            let h = header(&path).unwrap();
            assert_eq!(h.tracks.len(), 2);
            assert!(scan(&path, &h, &AtomicBool::new(false), |_| {}).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zlib_packets_are_bounded_and_truncation_is_detected() {
        let root = temp_root("split-deflate");
        let path = root.join("block");
        let payload = |bytes: &[u8], compression: Compression| {
            fs::write(&path, bytes).unwrap();
            let mut reader = PacketReader::open(&path).unwrap();
            let p = PacketRef {
                len: bytes.len() as u32,
                ..PacketRef::cue(0, None)
            };
            reader.payload(&p, &compression)
        };
        assert_eq!(
            payload(b"llo", Compression::Stripped(b"He".to_vec())).unwrap(),
            b"Hello"
        );
        let deflate = |data| miniz_oxide::deflate::compress_to_vec_zlib(data, 1);
        let z = deflate(b"valid");
        assert_eq!(payload(&z, Compression::Zlib).unwrap(), b"valid");
        assert!(payload(&z[..z.len() - 1], Compression::Zlib).is_err());
        let large = deflate(&vec![0; MAX_PACKET as usize + 1]);
        let error = payload(&large, Compression::Zlib).unwrap_err();
        assert!(error.starts_with("[MKV_SPLIT_SUBTITLE_FAILED]"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn flac_clock_allows_rounding_and_initial_delay_but_not_timeline_edits() {
        let clock = FlacClock {
            rate: 44100,
            block_size: Some(4096),
        };
        let start = 120_000_000;
        let samples = 4096 * 125_000;
        let pts = start + samples * 1_000_000_000 / 44100;
        assert!(clock
            .check(start, samples, pts + 900_000, 1_000_000)
            .is_ok());
        assert!(clock
            .check(start, samples, pts + 70_000_000, 1_000_000)
            .is_err());
        assert!(clock
            .check(start, samples, pts - 300_000_000, 1_000_000)
            .is_err());
    }

    #[test]
    fn variable_flac_reads_the_first_absolute_sample_after_lace_sizes() {
        let root = temp_root("split-variable");
        let path = root.join("block");
        for (lace, sizes) in [
            (2, vec![255, 1, 200]),
            (4, vec![]),
            (6, vec![0x41, 0, 0xbf]),
        ] {
            let block = [sizes, vec![0xff, 0xf9, 0x80, 0x08, 0xe1, 0x80, 0x80]].concat();
            fs::write(&path, &block).unwrap();
            let mut r = Reader::open(&path).unwrap();
            assert_eq!(
                r.variable_sample(block.len() as u64, lace, 3).unwrap(),
                4096
            );
            r.seek(0).unwrap();
            assert!(r.variable_sample(block.len() as u64 - 1, lace, 3).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
