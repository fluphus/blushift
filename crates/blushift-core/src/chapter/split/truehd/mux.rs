//! Start only the affected TrueHD tracks on a small Matroska input each.
//! Append their actual compressed bodies in track mode. A single common
//! origin shifts the video, other audio, subtitles and chapters together.
//! The source, ordinary split and verification inputs are never edited.

use super::*;
use crate::chapter::split::{
    configure_mkvmerge_locale, pipeline::packetizer_args, run_tool, sidecar::Sidecar,
    MAX_WARNING_LINES,
};
use matroska::Index;
use std::fs;
use std::process::Command;

impl Lead {
    fn span(&self) -> u64 {
        // Leave room for every decoded sample. Rounding down can make
        // VLC's interpolated clock carry the final AU into the picture.
        span_ns(self.units.len(), self.step)
    }

    fn write(&self, track: &Track) -> Result<(), String> {
        let mut file = Sidecar::create(&self.path, track.number, &track.entry).map_err(failure)?;
        for (i, unit) in self.units.iter().enumerate() {
            // Give a seek-based player a distinct timestamp immediately
            // before the picture, even at the default millisecond scale.
            let pts = if i + 1 == self.units.len() {
                self.span() - MS
            } else {
                self.step * i as u64
            };
            let reference = i
                .checked_sub(1)
                .map(|prev| (self.step * prev as u64) as i64 - pts as i64);
            file.preroll(pts, unit, discard_ns(self.step), reference)
                .map_err(failure)?;
        }
        file.finish().map_err(failure)?;
        Ok(())
    }
}

fn command(
    merge: &Path,
    file: &Path,
    output: &Path,
    h: &Header,
    leads: &[Lead],
    shift: u64,
) -> Command {
    let mut cmd = Command::new(merge);
    configure_mkvmerge_locale(&mut cmd);
    let order = h
        .tracks
        .iter()
        .map(|t| {
            if let Some(i) = leads.iter().position(|l| l.id == t.id) {
                format!("{}:0", i + 1)
            } else {
                format!("0:{}", t.id)
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let ids = leads
        .iter()
        .map(|l| l.id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mapping = leads
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}:{}:{}:0", leads.len() + 1, l.id, i + 1))
        .collect::<Vec<_>>()
        .join(",");
    cmd.args(packetizer_args(h))
        .arg("-o")
        .arg(output)
        .args([
            "--track-order",
            &order,
            "--append-mode",
            "track",
            "--append-to",
            &mapping,
        ])
        .arg("--sync")
        .arg(format!("-1:{}", shift / MS))
        .arg("--audio-tracks")
        .arg(format!("!{ids}"))
        .arg(file);
    for lead in leads {
        let start = shift - lead.span();
        // Index the one restart point in this input. Without an audio cue,
        // refreshing the selected track can seek straight past the pre-roll.
        cmd.args(["--cues", "0:iframes"])
            .arg("--sync")
            .arg(format!("0:{}", start / MS))
            .arg(&lead.path);
    }
    cmd.args([
        "+",
        "--no-video",
        "--no-subtitles",
        "--no-buttons",
        "--no-attachments",
        "--no-global-tags",
        "--no-chapters",
        "--audio-tracks",
        &ids,
    ]);
    for lead in leads {
        // A fully discarded last AU ends at its own PTS for mkvmerge's
        // track append clock. Preserve the body's original relative delay.
        cmd.arg("--sync").arg(format!("{}:1", lead.id));
    }
    cmd.arg(file);
    cmd
}

fn same_time(a: Option<u64>, b: Option<u64>, shift: u64) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.saturating_add(shift).abs_diff(y) <= MS,
        _ => false,
    }
}

fn verify(
    before: (&Header, &Index, Audit<'_>),
    after: (&Header, &Index, Audit<'_>),
    leads: &[Lead],
    shift: u64,
) -> Result<(), String> {
    let (a, ia, orig) = before;
    let (b, ib, output) = after;
    if a.tracks.len() != b.tracks.len()
        || ia.keys.len() != ib.keys.len()
        || ia
            .keys
            .iter()
            .zip(&ib.keys)
            .any(|(&(t, n), &(u, m))| n != m || t.saturating_add(shift).abs_diff(u) > MS)
    {
        return Err(mismatch("轨道数或视频关键帧变化"));
    }
    for (s, t) in a.tracks.iter().zip(&b.tracks) {
        let id = s.id;
        let x = &ia.tracks[id];
        let y = &ib.tracks[id];
        let lead = leads.iter().find(|l| l.id == id);
        let added = lead.map_or(0, |l| l.units.len() as u64);
        if s.codec != t.codec
            || s.flags != t.flags
            || s.name != t.name
            || s.language != t.language
            || s.kind != t.kind
            || x.frames + added != y.frames
        {
            return Err(mismatch(format!("轨道 {} 的属性或帧数变化", id + 1)));
        }
        let expected = lead.map_or(x.first.map(|v| v.saturating_add(shift)), |l| {
            Some(shift - l.span())
        });
        if !same_time(expected, y.first, 0)
            || (x.frames > 0 && x.end.saturating_add(shift).abs_diff(y.end) > MS * 2)
        {
            return Err(mismatch(format!("轨道 {} 起止时间变化", id + 1)));
        }
        if s.true_hd() {
            let from = &orig.body[id];
            let to = &output.body[id];
            if lead.is_some()
                && (to
                    .last_preroll_ns
                    .is_none_or(|last| last.abs_diff(shift - MS) > b.scale / 2)
                    || to
                        .first_ns
                        .is_none_or(|pts| pts.saturating_add(b.scale / 2) < shift))
            {
                return Err(mismatch(format!("轨道 {} 的预读与正文边界变化", id + 1)));
            }
            if !same_time(from.first_ns, to.first_ns, shift)
                || from.count + added != to.count
                || from.hash.clone().finalize() != to.hash.clone().finalize()
            {
                return Err(mismatch(format!(
                    "轨道 {} 的原始 TrueHD 码流或时间变化",
                    id + 1
                )));
            }
        }
        if x.packets.len() != y.packets.len()
            || x.packets.iter().zip(&y.packets).any(|(p, q)| {
                p.start.saturating_add(shift).abs_diff(q.start) > MS
                    || !same_time(p.duration, q.duration, 0)
            })
        {
            return Err(mismatch("字幕时间变化"));
        }
    }
    Ok(())
}

impl Source {
    pub(in crate::chapter::split) fn protect(
        &mut self,
        merge: &Path,
        target: Target,
        cancel: &AtomicBool,
        sink: &mut ProgressSink<'_>,
        warnings: &mut Vec<String>,
    ) -> Result<(PathBuf, Header, Index), String> {
        let Target { file, segment, cut } = target;
        cancelled(cancel)?;
        let dir = file.parent().ok_or_else(|| failure("临时目录不可用"))?;
        let h = matroska::header(&file)?;
        if h.tracks.len() != self.windows.len() {
            return Err(mismatch("临时文件的轨道数不符"));
        }
        let per = 29. / self.leads.len() as f64;
        let base = 70. + segment as f64 * per;
        let pct = |x: f64| base + per * x;
        sink.stage("verifying", pct(0.5), pct(0.6), "正在核对 TrueHD 起音…");
        let mut original = Audit::new(&h, &[]);
        let index = matroska::scan_with(
            &file,
            &h,
            cancel,
            |p| sink.splitting(p),
            Scan::Check(&mut original),
        )?;
        let mut leads = Vec::new();
        for track in h.tracks.iter().filter(|t| t.true_hd()) {
            let body = &original.body[track.id];
            let Some(start_ns) = body.first_ns else {
                continue;
            };
            let units = self.prefix(track, cut.saturating_add(start_ns), &body.first, cancel)?;
            if units.is_empty() {
                continue;
            }
            let step = unit_ns(&units[0])?;
            if track.default_ns != 0 && track.default_ns.abs_diff(step) > 1 {
                return Err(failure("音频包时长与主同步帧的采样率不一致"));
            }
            let lead = Lead {
                id: track.id,
                step,
                units,
                path: dir.join(format!("lead-{segment}-{}.mka", track.id)),
            };
            lead.write(track)?;
            leads.push(lead);
        }
        if leads.is_empty() {
            return Ok((file, h, index));
        }
        // Keep the shortest whole-millisecond interval covering every
        // decoder prefix, independent of any original source-track delay.
        let shift = leads.iter().map(Lead::span).max().unwrap_or(0);
        let output = dir.join(format!("independent-{segment}.mkv"));
        let mut cmd = command(merge, &file, &output, &h, &leads, shift);
        sink.stage("remuxing", pct(0.6), pct(0.86), "正在保留 TrueHD 起音…");
        let result = run_tool(&mut cmd, "mkvmerge", cancel, sink)?;
        warnings.extend(
            result
                .warnings
                .into_iter()
                .take(MAX_WARNING_LINES.saturating_sub(warnings.len())),
        );
        sink.stage("verifying", pct(0.86), pct(1.), "正在校验 TrueHD 码流…");
        let final_h = matroska::header(&output)?;
        let mut after = Audit::new(&final_h, &leads);
        let final_index = matroska::scan_with(
            &output,
            &final_h,
            cancel,
            |p| sink.splitting(p),
            Scan::Check(&mut after),
        )?;
        verify(
            (&h, &index, original),
            (&final_h, &final_index, after),
            &leads,
            shift,
        )?;
        self.leads[segment] = shift;
        for lead in leads {
            fs::remove_file(lead.path).map_err(failure)?;
        }
        fs::remove_file(file).map_err(failure)?;
        Ok((output, final_h, final_index))
    }
}
