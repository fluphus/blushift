//! Native Matroska S_HDMV/PGS. A display set starts at its PCS timestamp and
//! persists until the next PCS. Matroska may also specify BlockDuration. MKVToolNix
//! normally puts PCS..END in one block, but the segment boundaries are sufficient.
//!
//! Project both ends of each display onto the retained timeline. Even a bitmap
//! spanning many cuts is copied once. Decode definitions in discarded sets too:
//! a later PCS may still refer to them, including after a clear.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

const PDS: u8 = 0x14;
const ODS: u8 = 0x15;
const PCS: u8 = 0x16;
const WDS: u8 = 0x17;
const END: u8 = 0x80;
const EPOCH_START: u8 = 0x80;
// Match the Matroska reader's packet limit, also when one display is spread
// over several source blocks or uses cached definitions.
const MAX_DISPLAY_BYTES: usize = 8 << 20;
// The caller limits the decompressed source to 256 MiB. Allow room for
// synthesized clears and palette reconstruction while bounding expansion.
const MAX_OUTPUT_BYTES: usize = 512 << 20;
// Limit bookkeeping for pathological streams of tiny fragments. A normal
// maximum-size (24-bit) object split into 64 KiB segments needs about 257.
const MAX_SEGMENTS: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Packet {
    pub(super) start_ns: u64,
    pub(super) duration_ns: Option<u64>,
    pub(super) data: Vec<u8>,
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消字幕分割".into());
    }
    Ok(())
}

fn be16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

struct Timeline<'a> {
    ranges: &'a [(u64, u64)],
    elapsed: u64,
}

impl Timeline<'_> {
    // Called in source timestamp order. Discarded time maps to a single point.
    fn project(&mut self, time: u64) -> u64 {
        while let Some((&(start, end), rest)) = self.ranges.split_first() {
            if time < end {
                return self.elapsed + time.saturating_sub(start);
            }
            self.elapsed += end - start;
            self.ranges = rest;
        }
        self.elapsed
    }
}

struct Display<'a> {
    start: u64,
    duration: Option<u64>,
    pcs: &'a [u8],
    // Object ID and window ID. Keep the original PCS for flags, placement and crops.
    references: Vec<(u16, u8)>,
    segments: Vec<&'a [u8]>,
}

impl<'a> Display<'a> {
    fn new(packet: &Packet, pcs: &'a [u8]) -> Result<Self, String> {
        let body = &pcs[3..];
        if body.len() < 11 || be16(body) == 0 || be16(&body[2..]) == 0 {
            return Err("字幕合成段不完整或画面尺寸无效".into());
        }
        let count = usize::from(body[10]);
        if count > 2 {
            return Err("蓝光字幕合成对象超过两个".into());
        }
        let mut tail = &body[11..];
        let mut references = Vec::with_capacity(count);
        for _ in 0..count {
            if tail.len() < 8 {
                return Err("字幕合成段的对象引用不完整".into());
            }
            references.push((be16(tail), tail[2]));
            let len = if tail[3] & 0x80 != 0 { 16 } else { 8 };
            tail = tail.get(len..).ok_or("字幕对象的裁剪区域不完整")?;
        }
        if !tail.is_empty() {
            return Err("字幕合成段的对象数量与长度不符".into());
        }
        Ok(Self {
            start: packet.start_ns,
            // Some muxers use a zero duration for an indeterminate lifetime.
            duration: packet.duration_ns.filter(|&n| n != 0),
            pcs,
            references,
            segments: Vec::new(),
        })
    }

    fn resets_decoder(&self) -> bool {
        // Epoch start and acquisition point both carry independent definitions.
        self.pcs[10] & 0xc0 != 0
    }
}

#[derive(Default)]
struct Palette {
    version: u8,
    colors: Vec<Option<[u8; 4]>>,
    missing: bool,
}

impl Palette {
    fn update(&mut self, body: &[u8], kept: bool) {
        self.version = body[1];
        // PDS can update just a subset of entries. A later partial update
        // cannot repair an earlier one that was dropped from the output.
        self.missing |= !kept;
        // Palette indices are bytes. Use direct indexing, since dense palettes
        // are commonly redefined at every epoch, even before the selected cut.
        self.colors.resize(256, None);
        for c in body[2..].chunks_exact(5) {
            self.colors[usize::from(c[0])] = Some([c[1], c[2], c[3], c[4]]);
        }
    }

    fn write(&mut self, id: u8, data: &mut Vec<u8>) {
        let entries = self.colors.iter().flatten().count() as u16;
        data.push(PDS);
        data.extend_from_slice(&(2 + entries * 5).to_be_bytes());
        data.extend_from_slice(&[id, self.version]);
        for (index, color) in self.colors.iter().enumerate() {
            if let Some(color) = color {
                data.push(index as u8);
                data.extend_from_slice(color);
            }
        }
        self.missing = false;
    }
}

struct Object<'a> {
    version: u8,
    remaining: usize,
    fragments: Vec<&'a [u8]>,
    missing: bool,
}

// "missing" means defined in the source but not yet delivered to this output.
// Borrow the ODS fragments, including their original sequence and version bytes.
#[derive(Default)]
struct Decoder<'a> {
    windows: Option<&'a [u8]>,
    missing_windows: bool,
    palettes: BTreeMap<u8, Palette>,
    objects: BTreeMap<u16, Object<'a>>,
    fragments: usize,
    epoch_in_output: bool,
}

impl<'a> Decoder<'a> {
    fn object(&mut self, segment: &'a [u8], kept: bool) -> Result<(), String> {
        let body = &segment[3..];
        if body.len() < 5 {
            return Err("字幕图像分片不完整".into());
        }
        let id = be16(body);
        let first = body[3] & 0x80 != 0;
        let last = body[3] & 0x40 != 0;
        if first {
            if body.len() < 11 || be16(&body[7..]) == 0 || be16(&body[9..]) == 0 {
                return Err("字幕图像头不完整或尺寸无效".into());
            }
            let len = u32::from_be_bytes([0, body[4], body[5], body[6]]) as usize;
            if len <= 4 {
                return Err("字幕图像缺少位图数据".into());
            }
            if let Some(previous) = self.objects.remove(&id) {
                if previous.remaining != 0 {
                    return Err("上一幅字幕图像尚未结束".into());
                }
                self.fragments -= previous.fragments.len();
            }
            self.objects.insert(
                id,
                Object {
                    version: body[2],
                    remaining: len,
                    fragments: Vec::new(),
                    missing: !kept,
                },
            );
        }
        let obj = self.objects.get_mut(&id).ok_or("字幕图像分片缺少首段")?;
        if obj.remaining == 0 || obj.version != body[2] {
            return Err("字幕图像分片顺序或版本无效".into());
        }
        let size = body.len() - if first { 7 } else { 4 };
        obj.remaining = obj
            .remaining
            .checked_sub(size)
            .ok_or("字幕图像分片超出声明长度")?;
        if last != (obj.remaining == 0) {
            return Err("字幕图像结束标记与声明长度不符".into());
        }
        self.fragments += 1;
        if self.fragments > MAX_SEGMENTS {
            return Err("字幕图像分片数量超出限制".into());
        }
        obj.fragments.push(segment);
        Ok(())
    }

    fn apply(&mut self, set: &Display<'a>, kept: bool, cancel: &AtomicBool) -> Result<(), String> {
        if set.resets_decoder() {
            *self = Self::default();
        }
        let mut unfinished = 0usize;
        for &segment in &set.segments {
            check_cancel(cancel)?;
            let body = &segment[3..];
            match segment[0] {
                WDS => {
                    if body.is_empty() || body[0] > 2 || body.len() != 1 + usize::from(body[0]) * 9
                    {
                        return Err("字幕窗口数量与长度不符".into());
                    }
                    if body[1..]
                        .chunks_exact(9)
                        .any(|w| be16(&w[5..]) == 0 || be16(&w[7..]) == 0)
                    {
                        return Err("字幕窗口尺寸无效".into());
                    }
                    self.windows = Some(segment);
                    self.missing_windows = !kept;
                }
                PDS => {
                    if body.len() < 7 || (body.len() - 2) % 5 != 0 {
                        return Err("字幕色板条目长度无效".into());
                    }
                    self.palettes.entry(body[0]).or_default().update(body, kept);
                }
                ODS => {
                    self.object(segment, kept)?;
                    if body[3] & 0x80 != 0 {
                        unfinished += 1;
                    }
                    if body[3] & 0x40 != 0 {
                        unfinished -= 1;
                    }
                }
                _ => return Err(format!("不支持的字幕数据段 0x{:02X}", segment[0])),
            }
        }
        if unfinished != 0 {
            return Err("字幕图像缺少结束分片".into());
        }
        if !set.references.is_empty() && !self.palettes.contains_key(&set.pcs[12]) {
            return Err(format!("字幕缺少色板 {}", set.pcs[12]));
        }
        for &(id, window) in &set.references {
            if !self.objects.contains_key(&id) {
                return Err(format!("字幕缺少图像对象 {id}"));
            }
            if let Some(wds) = self.windows {
                if !wds[4..].chunks_exact(9).any(|w| w[0] == window) {
                    return Err(format!("字幕缺少窗口 {window}"));
                }
            }
        }
        Ok(())
    }

    fn encode(
        &mut self,
        set: &Display<'a>,
        continuous: bool,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        let id = set.pcs[12];
        let visible = !set.references.is_empty();
        let promote = !self.epoch_in_output && !set.resets_decoder();
        self.epoch_in_output = true;
        let mut palette = Vec::new();
        if let Some(p) = self.palettes.get_mut(&id).filter(|p| visible && p.missing) {
            p.write(id, &mut palette);
        }
        let mut objects = Vec::new();
        for &(object, _) in &set.references {
            let obj = self.objects.get_mut(&object).ok_or("字幕图像对象缺失")?;
            if obj.missing {
                objects.extend_from_slice(&obj.fragments);
                obj.missing = false;
            }
        }
        // A palette-only update assumes the preceding composition is still on
        // screen. If that composition was cut away, supply the full PCS and WDS.
        let repair = promote
            || !palette.is_empty()
            || !objects.is_empty()
            || (visible && (self.missing_windows || (!continuous && set.pcs[11] & 0x80 != 0)));
        let mut repaired = Vec::new();
        let parts = if repair {
            if let Some(wds) = self.windows {
                repaired.push(wds);
                self.missing_windows = false;
            }
            for &s in &set.segments {
                if s[0] == PDS && (palette.is_empty() || s[3] != id) {
                    repaired.push(s);
                }
            }
            if !palette.is_empty() {
                repaired.push(&palette);
            }
            repaired.extend(objects);
            repaired.extend(set.segments.iter().copied().filter(|s| s[0] == ODS));
            &repaired
        } else {
            &set.segments
        };
        // Pre-size once, so appending END never doubles a large bitmap buffer.
        let mut size = set.pcs.len() + 3;
        for part in parts {
            size += part.len();
            if size > MAX_DISPLAY_BYTES {
                return Err("重组后的单组字幕超过 8 MiB".into());
            }
        }
        let mut data = Vec::with_capacity(size);
        data.extend_from_slice(set.pcs);
        if promote {
            data[10] = EPOCH_START;
        }
        if repair {
            data[11] = 0;
        }
        for &s in parts {
            check_cancel(cancel)?;
            data.extend_from_slice(s);
        }
        data.extend_from_slice(&[END, 0, 0]);
        Ok(data)
    }
}

// Delay a synthetic clear until we know the next retained event. A replacement
// at the exact join already ends the previous image, and needs no extra clear.
struct Clear<'a> {
    at: u64,
    pcs: &'a [u8],
    windows: Option<&'a [u8]>,
}

impl Clear<'_> {
    fn packet(&self) -> Packet {
        let mut data = vec![PCS, 0, 11];
        data.extend_from_slice(&self.pcs[3..8]);
        data.extend_from_slice(&be16(&self.pcs[8..]).wrapping_add(1).to_be_bytes());
        data.extend_from_slice(&[0, 0, self.pcs[12], 0]);
        if let Some(windows) = self.windows {
            data.extend_from_slice(windows);
        }
        data.extend_from_slice(&[END, 0, 0]);
        Packet {
            start_ns: self.at,
            duration_ns: None,
            data,
        }
    }
}

#[derive(Default)]
struct Output<'a> {
    decoder: Decoder<'a>,
    packets: Vec<Packet>,
    bytes: usize,
    clear: Option<Clear<'a>>,
    previous_until: Option<u64>,
}

impl<'a> Output<'a> {
    fn push(&mut self, packet: Packet) -> Result<(), String> {
        self.bytes += packet.data.capacity() + std::mem::size_of::<Packet>();
        if self.bytes > MAX_OUTPUT_BYTES {
            return Err("单段字幕占用内存超过 512 MiB".into());
        }
        self.packets.push(packet);
        Ok(())
    }

    fn display(
        &mut self,
        set: &Display<'a>,
        next: u64,
        timeline: &mut Timeline<'_>,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        if next < set.start {
            return Err("字幕时间戳未按顺序排列".into());
        }
        let visible = !set.references.is_empty();
        let end = match set.duration {
            Some(n) => set
                .start
                .checked_add(n)
                .ok_or("字幕结束时间溢出")?
                .min(next),
            _ => next,
        };
        let start_ns = timeline.project(set.start);
        let expiry = timeline.project(end);
        let duration_ns = set.duration.map(|_| expiry - start_ns).filter(|&n| n != 0);
        // The Matroska block and the bitmap decoder have separate clocks.
        // Some muxers cap BlockDuration (e.g. at 4.5 s) even when an explicit
        // PGS clear arrives much later. Keep both timings when the next PCS
        // survives in the same interval. Do not resurrect an expired cue after
        // a cut, or extend an unclosed final cue to the end of the movie.
        let native_end = next != u64::MAX
            && timeline
                .ranges
                .first()
                .is_some_and(|&(a, b)| a <= end && next <= b);
        let until = if !visible || native_end {
            timeline.project(next)
        } else {
            expiry
        };
        if let Some(clear) = &self.clear {
            if clear.at < start_ns {
                self.push(clear.packet())?;
                self.clear = None;
            }
        }
        let keep = if visible {
            start_ns < expiry
        } else {
            // Preserve the source clear at a terminal cut too, unless a new
            // display at the join supersedes it.
            self.clear.is_some() && (start_ns < until || timeline.ranges.is_empty())
        };
        self.decoder.apply(set, keep, cancel)?;
        if keep {
            let continuous = self.previous_until == Some(set.start);
            let data = self.decoder.encode(set, continuous, cancel)?;
            self.push(Packet {
                start_ns,
                duration_ns,
                data,
            })?;
            self.clear = visible.then_some(Clear {
                at: until,
                pcs: set.pcs,
                windows: self.decoder.windows,
            });
        }
        self.previous_until = (visible && keep).then_some(end);
        Ok(())
    }
}

pub(super) fn clip(
    packets: &[Packet],
    ranges: &[(u64, u64)],
    cancel: &AtomicBool,
) -> Result<Vec<Packet>, String> {
    check_cancel(cancel)?;
    let mut source_limit = 0;
    for &(start, end) in ranges {
        check_cancel(cancel)?;
        if start < source_limit || start >= end {
            return Err("字幕分割范围无效或存在重叠".into());
        }
        source_limit = end;
    }
    if ranges.is_empty() {
        return Ok(Vec::new());
    }
    let mut timeline = Timeline { ranges, elapsed: 0 };
    let mut output = Output::default();
    let mut pending: Option<Display<'_>> = None;
    let mut previous = 0;
    for (index, packet) in packets.iter().enumerate() {
        check_cancel(cancel)?;
        if packet.start_ns < previous {
            return Err("字幕时间戳未按顺序排列".into());
        }
        previous = packet.start_ns;
        // A natural clear exactly on the final cut can close the display.
        // Later sets belong to other parts. Only finish an outstanding group.
        if packet.start_ns > source_limit && pending.is_none() {
            continue;
        }
        let mut bytes = packet.data.as_slice();
        if bytes.is_empty() {
            return Err("字幕数据包为空".into());
        }
        while !bytes.is_empty() {
            check_cancel(cancel)?;
            if bytes.len() < 3 {
                return Err("字幕数据段头不完整".into());
            }
            let len = 3 + usize::from(be16(&bytes[1..]));
            let (segment, rest) = bytes.split_at_checked(len).ok_or("字幕数据段被截断")?;
            bytes = rest;
            match segment[0] {
                PCS => {
                    if pending.is_some() {
                        return Err("上一组字幕缺少结束段".into());
                    }
                    if packet.start_ns > source_limit {
                        break;
                    }
                    pending = Some(Display::new(packet, segment)?);
                }
                END => {
                    if len != 3 {
                        return Err("字幕结束段长度无效".into());
                    }
                    let set = pending.take().ok_or("字幕结束段缺少合成段")?;
                    let next = if bytes.is_empty() {
                        packets.get(index + 1).map_or(u64::MAX, |p| p.start_ns)
                    } else {
                        packet.start_ns
                    };
                    output.display(&set, next, &mut timeline, cancel)?;
                }
                _ => {
                    let set = pending.as_mut().ok_or("字幕数据缺少起始合成段")?;
                    if set.segments.len() >= MAX_SEGMENTS {
                        return Err("单组字幕数据段数量超出限制".into());
                    }
                    set.segments.push(segment);
                }
            }
        }
    }
    if pending.is_some() {
        return Err("末组字幕缺少结束段".into());
    }
    if let Some(clear) = output.clear.take() {
        output.push(clear.packet())?;
    }
    Ok(output.packets)
}

#[cfg(test)]
mod tests;
