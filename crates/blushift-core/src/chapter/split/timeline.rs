//! Resolve the half-open source intervals once. Use the next source keyframe's
//! timestamp, not the previous frame's rounded end or the longest audio packet.
use super::matroska::{invalid, Index};
use super::MkvSplitPlan;

#[derive(Debug)]
pub(super) struct Part {
    pub ranges: Vec<(u64, u64)>,
    pub through_end: bool,
    pub frames: u64,
    /// Position and expected timestamp of the first keyframe after each gap.
    pub joins: Vec<(u64, u64)>,
}

impl Part {
    pub fn duration(&self) -> u64 {
        self.ranges.iter().map(|(start, end)| end - start).sum()
    }
}

/// ChapterTimeStart is in nanoseconds, but block timestamps are quantized.
/// A 24 fps chapter at 1.083333333 s can point to a keyframe at 1.083 s.
/// Treat less than half a tick as the same instant, capped to normal MKV
/// precision. Keep later requests, audio-only cuts and reported ranges exact.
pub(super) fn video_boundary(ns: u64, scale: u64) -> u64 {
    if !(2..=1_000_000).contains(&scale) {
        return ns;
    }
    let delta = ns % scale;
    if delta < scale - delta {
        ns - delta
    } else {
        ns
    }
}

pub(super) fn align(plan: &MkvSplitPlan, index: &Index) -> Result<Vec<Part>, String> {
    let end = index
        .tracks
        .iter()
        .map(|s| s.end)
        .chain(plan.source_duration_ns)
        .max()
        .unwrap_or(0);
    let count = index.anchor_frames();
    if end == 0 || (index.anchor.is_some() && (index.keys.is_empty() || index.keys[0].1 != 0)) {
        return Err(invalid("找不到视频的首个关键帧或文件时长"));
    }
    let boundary = |ns: u64| {
        if index.anchor.is_none() {
            return (ns.min(end), 0);
        }
        let ns = video_boundary(ns, index.scale);
        if ns == 0 {
            return (0, 0);
        }
        let i = index.keys.partition_point(|&(ts, _)| ts < ns);
        index.keys.get(i).copied().unwrap_or((end, count))
    };
    plan.segments
        .iter()
        .map(|segment| {
            let mut ranges: Vec<(u64, u64)> = Vec::new();
            let mut frames = 0;
            let mut through_end = false;
            let mut offset = 0;
            let mut joins = Vec::new();
            for (i, range) in segment.ranges.iter().enumerate() {
                let (start, first) = boundary(range.start_ns);
                let final_range =
                    segment.index + 1 == plan.segments.len() && i + 1 == segment.ranges.len();
                let effective_end = super::split_parts_range_end(
                    range.end_ns,
                    plan.source_duration_ns,
                    final_range,
                );
                let (stop, last) = effective_end.map(boundary).unwrap_or((end, count));
                if stop <= start || (index.anchor.is_some() && last <= first) {
                    return Err(invalid(format!(
                        "第 {} 段对齐后没有完整画面或音频，请调整切点",
                        segment.index + 1
                    )));
                }
                through_end = effective_end.is_none() || (index.anchor.is_some() && last == count);
                if let Some(prev) = ranges.last_mut().filter(|r| r.1 == start) {
                    prev.1 = stop;
                } else {
                    if !ranges.is_empty() && index.anchor.is_some() {
                        joins.push((frames, offset));
                    }
                    ranges.push((start, stop));
                }
                frames += last - first;
                offset += stop - start;
            }
            Ok(Part {
                ranges,
                through_end,
                frames,
                joins,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{matroska::Stats, PlannedSplitRange, PlannedSplitSegment};
    use super::*;

    const MS: u64 = 1_000_000;

    fn disc() -> Index {
        Index {
            scale: MS,
            anchor: Some(0),
            keys: vec![(0, 0), (2002 * MS, 48), (4004 * MS, 96), (6006 * MS, 144)],
            tracks: vec![Stats {
                frames: 192,
                end: 8008 * MS,
                ..Stats::default()
            }],
        }
    }

    fn plan(groups: &[&[(u64, Option<u64>)]]) -> MkvSplitPlan {
        MkvSplitPlan {
            source_mkv: Default::default(),
            output_dir: Default::default(),
            parts_spec: String::new(),
            segments: groups
                .iter()
                .enumerate()
                .map(|(index, ranges)| PlannedSplitSegment {
                    index,
                    target_path: Default::default(),
                    file_name: String::new(),
                    ranges: ranges
                        .iter()
                        .map(|&(start, end)| PlannedSplitRange {
                            start_ns: start * MS,
                            end_ns: end.map(|n| n * MS),
                        })
                        .collect(),
                })
                .collect(),
            total_duration_ns: Some(7300 * MS),
            source_duration_ns: Some(8008 * MS),
            true_hd_preroll: false,
        }
    }

    #[test]
    fn fractional_chapter_times_do_not_skip_an_equivalent_keyframe() {
        let mut p = plan(&[&[(0, Some(2002))], &[(2002, None)]]);
        let chapter = 2002 * MS + 333_333;
        p.segments[0].ranges[0].end_ns = Some(chapter);
        p.segments[1].ranges[0].start_ns = chapter;
        let parts = align(&p, &disc()).unwrap();
        assert_eq!(parts[0].frames, 48);
        assert_eq!(parts[1].ranges, [(2002 * MS, 8008 * MS)]);
        assert_eq!(
            super::super::build_parts_spec(&p.segments, p.source_duration_ns, MS).unwrap(),
            "-00:00:02.002000000,00:00:02.002000000-"
        );
        assert_eq!(p.segments[1].start_ns(), chapter);
        assert_eq!(video_boundary(chapter, 1), chapter);
        assert_eq!(video_boundary(chapter, 10 * MS), chapter);
        assert_eq!(video_boundary(2002 * MS + MS / 2, MS), 2002 * MS + MS / 2);
        assert_eq!(video_boundary(2002 * MS + 10, 100), 2002 * MS);
    }

    #[test]
    fn shared_keyframe_is_counted_only_on_the_right() {
        let p = plan(&[&[(0, Some(1990))], &[(1990, Some(4004))], &[(4004, None)]]);
        let parts = align(&p, &disc()).unwrap();
        assert_eq!(parts[0].ranges, [(0, 2002 * MS)]);
        assert_eq!(parts[1].ranges, [(2002 * MS, 4004 * MS)]);
        assert_eq!(parts[2].ranges, [(4004 * MS, 8008 * MS)]);
        assert_eq!(
            parts.iter().map(|p| p.frames).collect::<Vec<_>>(),
            [48, 48, 96]
        );
        assert!(!parts[1].through_end && parts[2].through_end);
    }

    #[test]
    fn gaps_are_mapped_on_the_video_clock_and_collapsed_only_if_contiguous() {
        let p = plan(&[&[(0, Some(1880)), (1900, Some(3990)), (5900, None)]]);
        let parts = align(&p, &disc()).unwrap();
        assert_eq!(parts[0].ranges, [(0, 4004 * MS), (6006 * MS, 8008 * MS)]);
        assert_eq!(parts[0].frames, 144);
        assert_eq!(parts[0].joins, [(96, 4004 * MS)]);
        assert_eq!(parts[0].duration(), 6006 * MS);
    }

    #[test]
    fn audio_without_video_uses_actual_end_and_exact_requested_samples() {
        let index = Index {
            scale: MS,
            anchor: None,
            keys: vec![],
            tracks: vec![Stats {
                first: Some(120 * MS),
                end: 8128 * MS,
                ..Stats::default()
            }],
        };
        let near_end = plan(&[&[(0, Some(1990))], &[(1990, Some(7508))]]);
        let parts = align(&near_end, &index).unwrap();
        assert_eq!(parts[0].ranges, [(0, 1990 * MS)]);
        assert_eq!(parts[1].ranges, [(1990 * MS, 8128 * MS)]);
        assert!(parts[1].through_end);
        let trimmed = align(&plan(&[&[(0, Some(7507))]]), &index).unwrap();
        assert_eq!(trimmed[0].duration(), 7507 * MS);
        assert!(!trimmed[0].through_end);
    }

    #[test]
    fn no_guess_for_missing_first_keyframe_or_empty_aligned_intervals() {
        let mut index = disc();
        assert!(align(&plan(&[&[(1, Some(1990))]]), &index).is_err());
        assert!(align(&plan(&[&[(7000, None)]]), &index).is_err());
        index.keys.remove(0);
        assert!(align(&plan(&[&[(0, None)]]), &index).is_err());
    }
}
