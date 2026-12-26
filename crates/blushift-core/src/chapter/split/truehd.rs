//! Optional independent TrueHD starts. Leave the normal lossless split alone:
//! it already retains every compressed packet, including extensions. For an
//! independent file the first packet may need decoder state from the previous
//! major sync. Locate that short prefix by matching the actual copied AU,
//! not by rounding a chapter time to an assumed packet number.

mod frames;
mod mux;
#[cfg(test)]
mod tests;

use super::matroska::{self, Header, Track};
use super::{cancelled, coded, codes, timeline, MkvSplitPlan, ProgressSink};
use frames::major;
pub(super) use frames::unit_ns;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub(super) const MS: u64 = 1_000_000;
pub(super) const MAX_UNITS: usize = 128;

/// TrueHD AU periods at both sample-rate families are fractional in ns.
/// The demuxer may truncate ns to samples (mpv) or round (libavformat).
/// Ceil the *single* AU duration to discard exactly 40/80/160 samples.
pub(super) fn discard_ns(step: u64) -> i64 {
    (step + 1) as i64
}

pub(super) fn span_ns(count: usize, step: u64) -> u64 {
    (count as u64 * step).div_ceil(MS) * MS
}
// Include a whole 256-frame lace even if the restart is in its last AU.
const LOOK_BACK: u64 = 400 * MS;
const LOOK_AHEAD: u64 = 30 * MS;
const MAX_REFS: usize = 1_000_000;

pub(super) fn failure(reason: impl std::fmt::Display) -> String {
    coded(
        codes::MKV_SPLIT_TRUEHD_FAILED,
        format!("无法安全补入 TrueHD 起音：{reason}。"),
    )
}

fn mismatch(reason: impl std::fmt::Display) -> String {
    coded(
        codes::MKV_SPLIT_VERIFY_FAILED,
        format!("TrueHD 起音校验失败：{reason}"),
    )
}

pub(super) enum Scan<'a, 'p> {
    Off,
    Locate(&'a mut Source),
    Check(&'a mut Audit<'p>),
}

#[derive(Clone, Copy)]
pub(super) struct Block {
    pub start: u64,
    pub offset: u64,
    pub len: u32,
    pub frames: u16,
    pub lacing: u8,
}

#[derive(Default)]
struct Windows {
    // Keep file offsets only. A feature-length disc can have millions of AUs.
    recent: VecDeque<Block>,
    selected: Vec<Block>,
    range: Option<(u64, u64)>,
}

impl Windows {
    fn keep(&mut self, block: Block, budget: &mut usize) -> Result<(), String> {
        if self
            .selected
            .last()
            .is_some_and(|last| last.offset >= block.offset)
        {
            return Ok(());
        }
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| failure("切点附近的音频块过多"))?;
        self.selected.push(block);
        Ok(())
    }

    fn mark(&mut self, time: u64, budget: &mut usize) -> Result<(), String> {
        let range = (
            time.saturating_sub(LOOK_BACK),
            time.saturating_add(LOOK_AHEAD),
        );
        self.range = Some(range);
        for i in 0..self.recent.len() {
            let block = self.recent[i];
            if (range.0..=range.1).contains(&block.start) {
                self.keep(block, budget)?;
            }
        }
        Ok(())
    }

    fn push(&mut self, block: Block, budget: &mut usize) -> Result<(), String> {
        if let Some(last) = self.recent.back() {
            if last.start > block.start {
                return Err(failure("音频时间戳倒退"));
            }
        }
        if self.recent.len() == 2048 {
            self.recent.pop_front();
        }
        self.recent.push_back(block);
        if self
            .range
            .is_some_and(|(a, b)| (a..=b).contains(&block.start))
        {
            self.keep(block, budget)?;
        }
        Ok(())
    }
}

pub(super) struct Source {
    path: PathBuf,
    video: bool,
    cuts: VecDeque<u64>,
    windows: Vec<Windows>,
    budget: usize,
    pub leads: Vec<u64>,
}

pub(super) struct Target {
    pub file: PathBuf,
    pub segment: usize,
    pub cut: u64,
}

impl Source {
    pub(super) fn new(h: &Header, plan: &MkvSplitPlan) -> Option<Self> {
        if !plan.true_hd_preroll || !h.tracks.iter().any(Track::true_hd) {
            return None;
        }
        let video = h.tracks.iter().any(|t| t.kind == 1);
        let cuts = plan
            .segments
            .iter()
            .map(|seg| {
                if video {
                    timeline::video_boundary(seg.start_ns(), h.scale)
                } else {
                    seg.start_ns()
                }
            })
            .filter(|&n| n > 0)
            .collect();
        Some(Self {
            path: plan.source_mkv.clone(),
            video,
            cuts,
            windows: h.tracks.iter().map(|_| Windows::default()).collect(),
            budget: MAX_REFS,
            leads: vec![0; plan.segments.len()],
        })
    }

    pub(super) fn keyframe(&mut self, time: u64) -> Result<(), String> {
        while self.cuts.front().is_some_and(|&cut| cut <= time) {
            let cut = self.cuts.pop_front().unwrap();
            for track in &mut self.windows {
                track.mark(if self.video { time } else { cut }, &mut self.budget)?;
            }
        }
        Ok(())
    }

    pub(super) fn block(&mut self, id: usize, block: Block) -> Result<(), String> {
        if !self.video {
            self.keyframe(block.start)?;
        }
        self.windows[id].push(block, &mut self.budget)
    }

    /// Match compressed bytes including input timing. Timestamps alone cannot
    /// disambiguate units sharing a millisecond in a Matroska file.
    fn prefix(
        &self,
        track: &Track,
        time: u64,
        first: &[u8],
        cancel: &AtomicBool,
    ) -> Result<Vec<Vec<u8>>, String> {
        if major(first) {
            unit_ns(first)?;
            return Ok(Vec::new());
        }
        let entries = &self.windows[track.id].selected;
        let from = entries.partition_point(|b| b.start < time.saturating_sub(LOOK_BACK));
        let mut file = File::open(&self.path).map_err(failure)?;
        let mut found = None;
        let mut recent = Vec::new();
        let mut step = 0;
        let mut epoch = 0;
        let mut buffer = Vec::new();
        let mut budget = 16usize << 20;
        for block in entries[from..]
            .iter()
            .take_while(|b| b.start <= time.saturating_add(LOOK_AHEAD))
        {
            cancelled(cancel)?;
            budget = budget
                .checked_sub(block.len as usize)
                .ok_or_else(|| failure("切点附近的音频数据过大"))?;
            buffer.resize(block.len as usize, 0);
            file.seek(SeekFrom::Start(block.offset)).map_err(failure)?;
            file.read_exact(&mut buffer).map_err(failure)?;
            block.each(&buffer, |i, au| {
                if major(au) {
                    step = unit_ns(au)?;
                    epoch = block.time(i, step);
                    recent.clear();
                }
                if step == 0 {
                    return Ok(());
                }
                let pts = block.time(i, step);
                // A real gap, an edit or an incompatible sample clock must not
                // be turned into a continuous pre-roll.
                if pts.abs_diff(epoch.saturating_add(step * recent.len() as u64)) > 2 * MS {
                    step = 0;
                    recent.clear();
                    return Ok(());
                }
                if au == first && pts.abs_diff(time) <= 3 * MS {
                    if found.is_some() {
                        return Err(failure("无法唯一确认切点音频包"));
                    }
                    // Keep walking the same sync group as well. A second
                    // byte-identical candidate would make the cut ambiguous.
                    found = Some(recent.clone());
                }
                if recent.len() == MAX_UNITS {
                    step = 0;
                    recent.clear();
                } else {
                    recent.push(au.to_owned());
                }
                Ok(())
            })?;
        }
        found.filter(|v| !v.is_empty()).ok_or_else(|| {
            failure(format!(
                "轨道 {} 的起点前没有可核对的主同步帧",
                track.id + 1
            ))
        })
    }
}

#[derive(Default)]
struct Body {
    hash: Sha256,
    first: Vec<u8>,
    first_ns: Option<u64>,
    last_preroll_ns: Option<u64>,
    count: u64,
}

/// Hash only the unchanged body. Compare the added pre-roll byte for byte.
pub(super) struct Audit<'a> {
    body: Vec<Body>,
    skip: &'a [Lead],
}

impl<'a> Audit<'a> {
    fn new(h: &Header, skip: &'a [Lead]) -> Self {
        Self {
            body: h.tracks.iter().map(|_| Body::default()).collect(),
            skip,
        }
    }

    pub(super) fn block(
        &mut self,
        id: usize,
        block: Block,
        bytes: &[u8],
        padding: i64,
    ) -> Result<(), String> {
        let lead = self.skip.iter().find(|l| l.id == id);
        let body = &mut self.body[id];
        let expected = lead.filter(|l| body.count < l.units.len() as u64);
        if padding != expected.map_or(0, |l| discard_ns(l.step))
            || (expected.is_some() && block.frames != 1)
        {
            return Err(mismatch(format!("轨道 {} 的预读丢弃标记不符", id + 1)));
        }
        block.each(bytes, |i, au| {
            let n = body.count;
            body.count += 1;
            if let Some(expected) = lead.and_then(|l| l.units.get(n as usize)) {
                if au != expected {
                    return Err(mismatch("补入的音频包发生变化"));
                }
                body.last_preroll_ns = Some(block.start);
                return Ok(());
            }
            if body.first.is_empty() {
                body.first.extend_from_slice(au);
                body.first_ns = Some(block.time(i, lead.map_or(0, |l| l.step)));
            }
            body.hash.update(au);
            Ok(())
        })
    }
}

struct Lead {
    id: usize,
    step: u64,
    units: Vec<Vec<u8>>,
    path: PathBuf,
}
