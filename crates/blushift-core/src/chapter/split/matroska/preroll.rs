//! Bounded lookup for VLC handoff. Only recognize a complete run of
//! individually discarded TrueHD AUs at time zero. A chapter offset, track
//! delay or DiscardPadding elsewhere is not evidence of a decoder prefix.

use super::{header, Compression, Reader, Track, CLUSTER};
use crate::chapter::split::truehd::{discard_ns, span_ns, unit_ns, MAX_UNITS, MS};
use std::io::Read;
use std::path::Path;

pub(in crate::chapter::split) fn preroll_span(path: &Path) -> Option<u64> {
    let h = header(path).ok()?;
    if h.clusters == 0 || h.scale > MS || !h.tracks.iter().any(Track::true_hd) {
        return None;
    }
    let mut r = Reader::open(path).ok()?;
    r.seek(h.clusters).ok()?;
    // The longest prefix starts at zero. Other protected tracks can start
    // later; all must finish before the first ordinary packet.
    let mut track = None;
    let mut count = 0usize;
    let mut step = 0;
    let mut last = 0;
    let mut cluster_end = h.clusters;
    let mut base = None;
    for _ in 0..4096 {
        if r.pos >= h.segment_end || r.pos - h.clusters > 16 << 20 {
            return None;
        }
        if r.pos == cluster_end {
            let cluster = r.element(h.segment_end).ok()?;
            if cluster.id != CLUSTER || cluster.open {
                return None;
            }
            cluster_end = cluster.end;
            base = None;
            continue;
        }
        let e = r.element(cluster_end).ok()?;
        match e.id {
            0xe7 => base = Some(r.uint(e).ok()?),
            0xa0 | 0xa3 => {
                if e.id == 0xa0 && e.end - e.data > 64 * 1024 {
                    return None;
                }
                let group = r.block(e).ok()?;
                let data = group.data?;
                r.seek(data.data).ok()?;
                let (number, reserved) = r.num(data.end, false).ok()?;
                let rel = i16::from_be_bytes([r.byte(data.end).ok()?, r.byte(data.end).ok()?]);
                let flags = r.byte(data.end).ok()?;
                let pts = base?
                    .checked_add_signed(i64::from(rel))?
                    .checked_mul(h.scale)?;
                if group.padding.unwrap_or(0) == 0 {
                    let span = span_ns(count, step);
                    // Audio-only Matroska commonly uses e.g. 20,832 ns
                    // ticks. The same intended millisecond marker can be
                    // rounded slightly in either direction by mkvmerge.
                    return (count > 0
                        && (last + MS).abs_diff(span) <= h.scale / 2
                        && pts.saturating_add(h.scale / 2) >= span)
                        .then_some(span);
                }
                if reserved || flags & 6 != 0 || data.end - r.pos > 8190 || group.extra.is_some() {
                    return None;
                }
                let t = h.tracks.iter().find(|t| t.number == number)?;
                if !t.true_hd()
                    || t.delay != 0
                    || t.unusual_timing
                    || t.compression != Compression::Plain
                {
                    return None;
                }
                if number == *track.get_or_insert(number) {
                    if count == 0 {
                        if pts != 0 || group.reference {
                            return None;
                        }
                        let mut au = vec![0u8; (data.end - r.pos) as usize];
                        r.file.read_exact(&mut au).ok()?;
                        r.pos = data.end;
                        step = unit_ns(&au).ok()?;
                        if usize::from(u16::from_be_bytes([au[0], au[1]]) & 0xfff) * 2 != au.len() {
                            return None;
                        }
                    }
                    if count == MAX_UNITS
                        || group.padding != Some(discard_ns(step))
                        || pts < last
                        || pts.abs_diff(count as u64 * step) > MS
                    {
                        return None;
                    }
                    count += 1;
                    last = pts;
                }
            }
            _ => {}
        }
        r.seek(e.end).ok()?;
    }
    None
}
