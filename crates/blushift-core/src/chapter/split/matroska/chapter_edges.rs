//! mkvmerge splits on media ticks. A more precise ChapterTimeStart can
//! leave the *same* chapter in both files for a fraction of a tick. Only
//! correct confirmed duplicates at requested, original chapter boundaries.
//! Use same-size EBML Void elements so SeekHead, Cues and media never move.

use super::{header, unsigned, Fields, Reader};
use crate::chapter::split::{cancelled, coded, codes, MkvSplitPlan, PlannedSplitSegment};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[cfg(test)]
mod tests;

const MAX_BYTES: u64 = 2 << 20;

struct Mark {
    uid: u64,
    start: u64,
    end: Option<u64>,
    atom: Range<usize>,
    payload: usize,
    time: Range<usize>,
}

// Only one flat, local, ordinary edition. Leave CRC-covered, ordered,
// linked, nested and unrecognized structures to their original author.
fn parse(bytes: &[u8]) -> Option<Vec<Mark>> {
    let mut chapters = Fields::new(bytes);
    let mut edition = None;
    while let Some((id, data)) = chapters.next().ok()? {
        match id {
            0x45b9 if edition.is_none() => {
                edition = Some((data, bytes.len() - chapters.rest.len()))
            }
            0xec => {}
            _ => return None,
        }
    }
    let (edition, offset) = edition?;
    let mut fields = Fields::new(edition);
    let mut marks = Vec::<Mark>::new();
    while !fields.rest.is_empty() {
        let at = offset - fields.rest.len();
        let (id, atom) = fields.next().ok()??;
        match id {
            0x45db | 0x45bc | 0x4520 | 0xec => continue, // default, UID, display, void
            0x45bd | 0x45dd if unsigned(atom).ok()? == 0 => continue,
            0xb6 if marks.len() < crate::chapter::MAX_CHAPTERS => {}
            _ => return None,
        }
        let end_offset = offset - fields.rest.len();
        let mut attrs = Fields::new(atom);
        let (mut uid, mut start, mut end) = (None, None, None);
        while let Some((tag, value)) = attrs.next().ok()? {
            match tag {
                0x73c4 if uid.is_none() => uid = Some(unsigned(value).ok()?),
                0x91 if start.is_none() && !value.is_empty() => {
                    let pos = end_offset - attrs.rest.len();
                    start = Some((unsigned(value).ok()?, pos - value.len()..pos));
                }
                0x92 if end.is_none() => end = Some(unsigned(value).ok()?),
                0x98 if unsigned(value).ok()? == 0 => {}
                0x4598 if unsigned(value).ok()? == 1 => {}
                0x80 | 0x5654 | 0x63c3 | 0xec => {} // display, string UID, physical equivalent, void
                _ => return None,
            }
        }
        let (start, time) = start?;
        let uid = uid.filter(|id| *id != 0)?;
        if end.is_some_and(|n| n < start)
            || marks
                .last()
                .is_some_and(|m| m.start > start || m.end.is_some_and(|n| n > start))
            || marks.iter().any(|m| m.uid == uid)
        {
            return None;
        }
        marks.push(Mark {
            uid,
            start,
            end,
            time,
            atom: at..end_offset,
            payload: end_offset - atom.len(),
        });
    }
    (!marks.is_empty()).then_some(marks)
}

struct Table {
    offset: u64,
    scale: u64,
    marks: Vec<Mark>,
    bytes: Vec<u8>,
}

impl Table {
    fn read(path: &Path) -> Option<Self> {
        let h = header(path).ok()?;
        if h.protected_chapters || !h.tracks.iter().any(|t| t.kind == 1) {
            return None;
        }
        let element = h.chapters?;
        let bytes = Reader::open(path).ok()?.bytes(element, MAX_BYTES).ok()?;
        let marks = parse(&bytes)?;
        Some(Self {
            offset: element.data,
            scale: h.scale,
            marks,
            bytes,
        })
    }

    fn official_cut(&self, ns: u64) -> bool {
        // Leave even an unusually short original chapter intact. Check both
        // neighbors in case the source has explicit end times or gaps.
        let Ok(i) = self.marks.binary_search_by_key(&ns, |m| m.start) else {
            return false;
        };
        if i == 0 || !(1..=1_000_000).contains(&self.scale) {
            return false;
        }
        let prev = &self.marks[i - 1];
        let stop = self.marks[i]
            .end
            .or_else(|| self.marks.get(i + 1).map(|m| m.start));
        prev.end.is_none_or(|end| end == ns)
            && ns - prev.start > self.scale
            && stop.is_none_or(|end| end.saturating_sub(ns) > self.scale)
    }

    fn remove_edge(&self, first: bool) -> Option<Vec<u8>> {
        if self.marks.len() < 2 {
            return None;
        }
        let mark = if first {
            &self.marks[0]
        } else {
            self.marks.last()?
        };
        let mut fixed = self.bytes.clone();
        fixed[mark.atom.start] = 0xec; // ChapterAtom and Void both use a one-byte ID.
        fixed[mark.payload..mark.atom.end].fill(0);
        if first {
            let range = self.marks[1].time.clone();
            let value = mark.start.to_be_bytes();
            fixed[range.clone()].copy_from_slice(&value[8 - range.len()..]);
        }
        let checked = parse(&fixed)?;
        if checked.len() + 1 != self.marks.len() || checked[0].start != self.marks[0].start {
            return None;
        }
        Some(fixed)
    }

    fn repair(&self, path: &Path, first: bool) -> Result<(), String> {
        let Some(fixed) = self.remove_edge(first) else {
            return Ok(());
        };
        let failed = |e| {
            coded(
                codes::MKV_SPLIT_VERIFY_FAILED,
                format!("无法校验临时文件的章节边界：{e}"),
            )
        };
        let mut options = OpenOptions::new();
        options.write(true).read(true);
        // Only write the just-verified header of a private staging file.
        // Exclusive access on Windows also excludes aliases of the open source.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0).custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        if !fs::symlink_metadata(path).map_err(failed)?.is_file() {
            return Err(failed(std::io::ErrorKind::InvalidInput.into()));
        }
        let mut file = options.open(path).map_err(failed)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if file.metadata().map_err(failed)?.nlink() != 1 {
                return Err(failed(std::io::ErrorKind::InvalidInput.into()));
            }
        }
        let mut check = vec![0; self.bytes.len()];
        let mut compare = |file: &mut File, expected: &[u8]| {
            file.seek(SeekFrom::Start(self.offset)).map_err(failed)?;
            file.read_exact(&mut check).map_err(failed)?;
            if check != expected {
                return Err(failed(std::io::ErrorKind::InvalidData.into()));
            }
            Ok(())
        };
        compare(&mut file, &self.bytes)?;
        file.seek(SeekFrom::Start(self.offset)).map_err(failed)?;
        file.write_all(&fixed).map_err(failed)?;
        compare(&mut file, &fixed)
    }
}

pub(in crate::chapter::split) fn clean(
    plan: &MkvSplitPlan,
    staged: &[(&PlannedSplitSegment, PathBuf, u64)],
    cancel: &AtomicBool,
    // Actual source keyframe, if indexed, and the output's common shift.
    clock: impl Fn(usize) -> (Option<u64>, u64),
) -> Result<(), String> {
    if staged.len() < 2 {
        return Ok(());
    }
    let Some(source) = Table::read(&plan.source_mkv) else {
        return Ok(());
    };
    let _guard = File::open(&plan.source_mkv).map_err(super::invalid)?;
    for pair in staged.windows(2) {
        cancelled(cancel)?;
        let [(prev, left, _), (next, right, _)] = pair else {
            continue;
        };
        let cut = next.start_ns();
        if prev.ranges.len() != 1
            || next.ranges.len() != 1
            || prev.end_ns() != Some(cut)
            || !source.official_cut(cut)
        {
            continue;
        }
        let (aligned, lead) = clock(next.index);
        let half = (source.scale - 1) / 2;
        if aligned.is_some_and(|time| time.abs_diff(cut) > half) {
            continue;
        }
        let (Some(a), Some(b)) = (Table::read(left), Table::read(right)) else {
            continue;
        };
        let last = a.marks.last().unwrap();
        let first = &b.marks[0];
        if last.uid != first.uid || first.start != lead {
            continue;
        }
        // The side and exact size of a rounding artifact are determined by
        // the source clock. A different short interval can be intentional,
        // e.g. when the next keyframe is well after the requested chapter.
        let after = cut % source.scale;
        let before = (source.scale - after) % source.scale;
        let (origin, prev_lead) = clock(prev.index);
        let boundary = cut
            .saturating_sub(origin.unwrap_or(prev.start_ns()))
            .saturating_add(prev_lead);
        // If there is no ChapterTimeEnd, an AC-3 packet can extend a file
        // beyond its last picture. Prefer the actual video cut over Duration.
        let tail = match (last.end, aligned) {
            (Some(end), _) => end.checked_sub(last.start),
            (None, Some(time)) => time.checked_sub(cut),
            _ => crate::chapter::split::read_mkv_duration_ns(left)
                .and_then(|end| end.checked_sub(last.start)),
        };
        if before <= half && last.start.abs_diff(boundary) <= source.scale && tail == Some(before) {
            a.repair(left, false)?;
        } else if let Some(second) = b.marks.get(1) {
            if after <= half
                && second.start - first.start == after
                && first.end.is_none_or(|end| end == second.start)
            {
                b.repair(right, true)?;
            }
        }
    }
    Ok(())
}
