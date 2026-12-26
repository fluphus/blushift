//! Keep Matroska subtitle payloads intact (including ASS event fields, fonts
//! referenced by CodecPrivate and WebVTT block additions). Only packet timestamps
//! and durations are mapped to the output timeline. Feed mkvmerge a temporary MKS
//! instead of converting styled or bitmap subtitles to another subtitle format.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::matroska::{Fields, PacketReader, Stats, Track};
use super::sidecar::{field, uint, Sidecar};
use super::timeline::Part;
use super::{cancelled, coded, codes, pgs};

fn failure(message: impl std::fmt::Display) -> String {
    coded(
        codes::MKV_SPLIT_SUBTITLE_FAILED,
        format!("无法保留跨段字幕：{message}"),
    )
}

pub(super) fn path(dir: &Path, seg: usize, id: usize) -> PathBuf {
    dir.join(format!("sub-{seg}-{id}.mks"))
}

impl Sidecar {
    fn subtitle(path: &Path, track: &Track) -> Result<Self, String> {
        let mut fields = Fields::new(&track.entry);
        let mut entry = Vec::new();
        while let Some((id, raw)) = fields.next()? {
            // Data is decompressed. Do not reapply the source's encoding, CRC,
            // default duration, or a stale source index to this temporary file.
            if !matches!(id, 0x6d80 | 0xbf | 0x23e383 | 0xec) {
                entry.extend(field(id, raw));
            }
        }
        Self::create(path, track.number, &entry).map_err(failure)
    }
}

/// When no video sets the boundaries, mkvmerge might have no tracks left to
/// split at all. Supply exact timing markers so it can still cut chapters, tags,
/// attachments and other audio. These markers are always dropped before publish.
pub(super) fn clock(path: &Path, parts: &[Part]) -> Result<(), String> {
    let mut file = Sidecar::create(
        path,
        1,
        &[
            uint(0xd7, 1),
            uint(0x73c5, 1),
            uint(0x83, 17),
            field(0x86, b"S_TEXT/UTF8"),
        ]
        .concat(),
    )
    .map_err(failure)?;
    let mut points = BTreeSet::from([0]);
    for part in parts {
        for &(start, end) in &part.ranges {
            points.insert(start);
            points.insert(end);
        }
    }
    let points: Vec<_> = points.into_iter().collect();
    for pair in points.windows(2) {
        file.write(pair[0], Some(pair[1] - pair[0]), b".", None)
            .map_err(failure)?;
    }
    file.finish().map(|_| ()).map_err(failure)
}

fn intersection(start: u64, end: u64, range: (u64, u64), offset: u64) -> Option<(u64, u64)> {
    let begin = start.max(range.0);
    let stop = end.min(range.1);
    if stop <= begin {
        return None;
    }
    Some((offset + (begin - range.0), stop - begin))
}

pub(super) fn needs_clipping(stats: &Stats, parts: &[Part]) -> bool {
    let cuts: BTreeSet<u64> = parts
        .iter()
        .flat_map(|p| p.ranges.iter().flat_map(|&(a, b)| [a, b]))
        .collect();
    stats.packets.iter().any(|p| {
        let Some(duration) = p.duration else {
            return true;
        };
        duration > 0
            && cuts
                .range((p.start + 1)..)
                .next()
                .is_some_and(|&ns| ns < p.start + duration)
    })
}

#[derive(Debug, PartialEq)]
struct Clip {
    packet: usize,
    start: u64,
    duration: u64,
}

fn map_cues(stats: &Stats, parts: &[Part], cancel: &AtomicBool) -> Result<Vec<Vec<Clip>>, String> {
    let mut windows = Vec::new();
    let mut episodes: Vec<Vec<Clip>> = parts.iter().map(|_| Vec::new()).collect();
    for (i, part) in parts.iter().enumerate() {
        let mut offset = 0;
        for &range in &part.ranges {
            windows.push((range, i, offset));
            offset += range.1 - range.0;
        }
    }
    let mut count = 0;
    let packets = &stats.packets;
    let mut order: Vec<_> = (0..packets.len()).collect();
    order.sort_by_key(|i| packets[*i].start);
    for (n, &id) in order.iter().enumerate() {
        if n % 1024 == 0 {
            cancelled(cancel)?;
        }
        let p = &packets[id];
        let end = if let Some(duration) = p.duration {
            p.start.saturating_add(duration)
        } else if let Some(&next) = order.get(n + 1) {
            packets[next].start
        } else {
            windows.last().map_or(0, |w| w.0 .1)
        };
        let first = windows.partition_point(|w| w.0 .1 <= p.start);
        for &(range, i, offset) in &windows[first..] {
            if range.0 >= end {
                break;
            }
            if let Some((start, duration)) = intersection(p.start, end, range, offset) {
                // A single cue may survive on both sides of a removed interval.
                // Preserve one ASS ReadOrder per event in the same file. Across
                // different files each episode still gets its own copy.
                if let Some(last) = episodes[i].last_mut() {
                    if last.packet == id && last.start + last.duration == start {
                        last.duration += duration;
                        continue;
                    }
                }
                count += 1;
                if count > 1_500_000 {
                    return Err(failure("字幕跨越的范围过多"));
                }
                episodes[i].push(Clip {
                    packet: id,
                    start,
                    duration,
                });
            }
        }
    }
    Ok(episodes)
}

pub(super) fn prepare(
    source: &Path,
    dir: &Path,
    track: &Track,
    stats: &Stats,
    parts: &[Part],
    cancel: &AtomicBool,
) -> Result<Vec<usize>, String> {
    let mut reader = PacketReader::open(source)?;
    let mut counts = Vec::with_capacity(parts.len());
    if track.pgs() {
        // One language at a time. Never retain all PGS tracks of a disc at once.
        let mut input = Vec::with_capacity(stats.packets.len());
        let mut budget = 256usize << 20;
        for packet in &stats.packets {
            cancelled(cancel)?;
            let data = reader.payload(packet, &track.compression)?;
            budget = budget
                .checked_sub(data.len())
                .ok_or_else(|| failure("单条 PGS 轨道解压后超过 256 MiB"))?;
            input.push(pgs::Packet {
                start_ns: packet.start,
                duration_ns: packet.duration,
                data,
            });
        }
        input.sort_by_key(|p| p.start_ns);
        for (i, part) in parts.iter().enumerate() {
            cancelled(cancel)?;
            let packets = pgs::clip(&input, &part.ranges, cancel)
                .map_err(|e| cancelled(cancel).err().unwrap_or_else(|| failure(e)))?;
            let mut out = Sidecar::subtitle(&path(dir, i, track.id), track)?;
            for p in packets {
                cancelled(cancel)?;
                out.write(p.start_ns, p.duration_ns, &p.data, None)
                    .map_err(failure)?;
            }
            counts.push(out.finish().map_err(failure)?);
        }
    } else {
        let mut budget = 512usize << 20;
        for (i, clips) in map_cues(stats, parts, cancel)?.into_iter().enumerate() {
            let mut out = Sidecar::subtitle(&path(dir, i, track.id), track)?;
            for clip in clips {
                cancelled(cancel)?;
                let p = &stats.packets[clip.packet];
                let data = reader.payload(p, &track.compression)?;
                let extra = reader.extra(p)?;
                budget = budget
                    .checked_sub(data.len() + extra.as_ref().map_or(0, Vec::len))
                    .ok_or_else(|| failure("单条字幕解压后过大"))?;
                out.write(clip.start, Some(clip.duration), &data, extra.as_deref())
                    .map_err(failure)?;
            }
            counts.push(out.finish().map_err(failure)?);
        }
    }
    Ok(counts)
}

/// Compare each finished track against its own compact MKS. Re-open one
/// sidecar at a time rather than retaining the decompressed cues for all
/// languages and all outputs. Matroska rounds times to the output tick.
pub(super) fn verify(
    file: &Path,
    sidecar: &Path,
    track: &Track,
    actual: &Stats,
    shift: u64,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if actual.packets.is_empty() {
        return Ok(()); // The caller already compared the planned packet count.
    }
    let mismatch = |what: &str| {
        coded(
            codes::MKV_SPLIT_VERIFY_FAILED,
            format!("封装后字幕轨 {} 的{what}不一致", track.id + 1),
        )
    };
    let source = super::matroska::header(sidecar)?;
    let expected = super::matroska::scan(sidecar, &source, cancel, |_| {})?;
    let packets = &expected.tracks[0].packets;
    if packets.len() != actual.packets.len() {
        return Err(mismatch("条目数"));
    }
    let mut before = PacketReader::open(sidecar)?;
    let mut after = PacketReader::open(file)?;
    for (a, b) in packets.iter().zip(&actual.packets) {
        cancelled(cancel)?;
        let duration_matches = match (a.duration, b.duration) {
            (Some(first), Some(second)) => first.abs_diff(second) <= 1_000_000,
            (None, None) => true,
            _ => false,
        };
        if a.start.saturating_add(shift).abs_diff(b.start) > 1_000_000 || !duration_matches {
            return Err(mismatch("时间"));
        }
        if before.payload(a, &source.tracks[0].compression)?
            != after.payload(b, &track.compression)?
            || before.extra(a)? != after.extra(b)?
        {
            return Err(mismatch("内容"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cues_are_half_open_and_rebased_even_in_a_join() {
        assert_eq!(intersection(18, 22, (0, 20), 0), Some((18, 2)));
        assert_eq!(intersection(18, 22, (20, 30), 0), Some((0, 2)));
        assert_eq!(intersection(18, 32, (30, 40), 10), Some((10, 2)));
        assert_eq!(intersection(18, 20, (20, 30), 0), None);
        assert_eq!(intersection(30, 32, (20, 30), 0), None);
        assert_eq!(intersection(20, 20, (20, 30), 0), None);
    }
    #[test]
    fn one_event_survives_gaps_without_duplicate_ass_read_orders() {
        use super::super::matroska::PacketRef;
        let stats = Stats {
            packets: vec![PacketRef::cue(15, Some(25)), PacketRef::cue(32, Some(4))],
            ..Stats::default()
        };
        let part = |ranges| Part {
            ranges,
            frames: 0,
            joins: vec![],
            through_end: false,
        };
        let parts = [part(vec![(0, 16), (24, 34)]), part(vec![(34, 45)])];
        let clips = map_cues(&stats, &parts, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            clips[0],
            [
                Clip {
                    packet: 0,
                    start: 15,
                    duration: 11
                },
                Clip {
                    packet: 1,
                    start: 24,
                    duration: 2
                },
            ]
        );
        assert_eq!(
            clips[1],
            [
                Clip {
                    packet: 0,
                    start: 0,
                    duration: 6
                },
                Clip {
                    packet: 1,
                    start: 0,
                    duration: 2
                },
            ]
        );
    }
}
