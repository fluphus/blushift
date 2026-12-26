//! The ordinary path remains a single mkvmerge invocation. If a track needs
//! separate treatment, split the remaining tracks, rebuild the affected tracks,
//! then verify the complete remux before returning it for publication.

use super::{
    audio,
    matroska::{self, Header, Index, Track, FLAGS},
    subtitles,
    timeline::{self, Part},
    truehd,
};
use super::{
    cancelled, coded, codes, configure_mkvmerge_locale, mkvextract_for, run_tool, MkvSplitPlan,
    MkvmergeEnv, MkvmergeLocation, ProgressSink, MAX_WARNING_LINES,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

// Native MLP parsing can discard the final access unit (mkvmerge 82/97)
// and a second pass can drop the beginning of a split up to the next major
// sync. Keep existing Matroska packets on both passes, including on append.
// The option applies to Matroska inputs only. Raw FLAC still uses its parser.
pub(super) fn packetizer_args(header: &Header) -> &'static [&'static str] {
    if header.tracks.iter().any(Track::mlp) {
        &["--engage", "force_passthrough_packetizer"]
    } else {
        &[]
    }
}

fn verify_error(reason: impl std::fmt::Display) -> String {
    coded(
        codes::MKV_SPLIT_VERIFY_FAILED,
        format!("分割结果校验失败：{reason}"),
    )
}

pub(super) fn selected(tracks: &[Track]) -> (Vec<usize>, Vec<usize>) {
    let ids = |predicate: fn(&Track) -> bool| {
        tracks
            .iter()
            .filter(|t| predicate(t))
            .map(|t| t.id)
            .collect()
    };
    (ids(Track::flac), ids(Track::subtitle))
}

pub(super) fn ids(path: &Path) -> Result<(Vec<usize>, Vec<usize>), String> {
    Ok(selected(&matroska::header(path)?.tracks))
}

struct Flac {
    extract: PathBuf,
    flac: PathBuf,
}

impl Flac {
    fn resolve(env: &MkvmergeEnv, merge: &Path) -> Result<Self, String> {
        let extract = mkvextract_for(merge).ok_or_else(|| {
            coded(
                codes::MKVEXTRACT_NOT_FOUND,
                "这个文件含 FLAC 音轨。请修复 MKVToolNix，或选择同时包含 mkvmerge 和 mkvextract 的目录。",
            )
        })?;
        let flac = env
            .flac_path
            .clone()
            .filter(|p| p.is_absolute() && crate::platform::tools::is_executable(p))
            .ok_or_else(|| {
                coded(
                    codes::FLAC_NOT_FOUND,
                    "这个文件含 FLAC 音轨。请先安装 flac 或设置 BLUSHIFT_FLAC_PATH。",
                )
            })?;
        Ok(Self { extract, flac })
    }
    fn extract(
        &self,
        source: &Path,
        files: impl Iterator<Item = (usize, PathBuf)>,
        cancel: &AtomicBool,
        sink: &mut ProgressSink<'_>,
    ) -> Result<(), String> {
        let mut command = Command::new(&self.extract);
        configure_mkvmerge_locale(&mut command);
        command.arg(source).arg("tracks");
        for (id, path) in files {
            command.arg(format!("{id}:{}", path.display()));
        }
        run_tool(&mut command, "mkvextract", cancel, sink)?;
        Ok(())
    }
}

pub(super) struct Pipeline {
    header: Header,
    restart: Option<truehd::Source>,
    parts: Vec<Part>,
    flac: Option<Flac>,
    pub audio: Vec<usize>,
    pub subs: Vec<usize>,
    kept: Vec<usize>,
    clock: bool,
    encoded: Vec<Vec<audio::Encoded>>,
    counts: Vec<Vec<usize>>,
    warnings: Vec<String>,
}

impl Pipeline {
    pub fn inspect(
        plan: &MkvSplitPlan,
        tool: &MkvmergeLocation,
        env: &MkvmergeEnv,
    ) -> Result<Self, String> {
        let header = matroska::header(&plan.source_mkv)?;
        let (audio, subs) = selected(&header.tracks);
        let flac = if audio.is_empty() {
            None
        } else {
            Some(Flac::resolve(env, &tool.path)?)
        };
        let warnings = header
            .tracks
            .iter()
            .filter(|t| t.kind == 17 && !t.subtitle())
            .take(MAX_WARNING_LINES)
            .map(|t| {
                format!(
                    "字幕轨 {}（{}）按原格式分割，跨切点的显示时间请手动核对。",
                    t.id, t.codec
                )
            })
            .collect();
        Ok(Self {
            restart: truehd::Source::new(&header, plan),
            header,
            parts: vec![],
            flac,
            audio,
            subs,
            kept: vec![],
            clock: false,
            encoded: vec![],
            counts: vec![],
            warnings,
        })
    }

    pub fn active(&self) -> bool {
        !self.audio.is_empty() || !self.subs.is_empty()
    }

    pub fn analyzing(&self) -> bool {
        self.active() || self.restart.is_some()
    }

    pub fn true_hd_lead(&self, segment: usize) -> Option<u64> {
        self.restart.as_ref().map(|s| s.leads[segment])
    }

    pub fn aligned_range(&self, segment: usize) -> Option<(u64, u64)> {
        let part = self.parts.get(segment)?;
        (part.ranges.len() == 1).then(|| part.ranges[0])
    }

    pub fn warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    pub fn prepare(
        &mut self,
        plan: &MkvSplitPlan,
        dir: &Path,
        cancel: &AtomicBool,
        sink: &mut ProgressSink<'_>,
    ) -> Result<(), String> {
        if !self.analyzing() {
            return Ok(());
        }
        sink.stage("analyzing", 0., 10., "正在核对轨道与关键帧…");
        let scan = self
            .restart
            .as_mut()
            .map_or(truehd::Scan::Off, truehd::Scan::Locate);
        let index = matroska::scan_with(
            &plan.source_mkv,
            &self.header,
            cancel,
            |p| sink.splitting(p),
            scan,
        )?;
        self.parts = timeline::align(plan, &index)?;
        if !self.active() {
            return Ok(());
        }
        // A joined video is appended per track. Copying even a short cue
        // this way would rebase it on the previous subtitle's end.
        if self.audio.is_empty() && !self.parts.iter().any(|p| p.ranges.len() > 1) {
            self.subs.retain(|&id| {
                self.header.tracks[id].pgs()
                    || subtitles::needs_clipping(&index.tracks[id], &self.parts)
            });
            if self.subs.is_empty() {
                return Ok(());
            }
        }
        self.kept = (0..self.header.tracks.len())
            .filter(|id| !self.audio.contains(id) && !self.subs.contains(id))
            .collect();
        self.clock = index.anchor.is_none();
        if self.clock {
            subtitles::clock(&dir.join("markers.mks"), &self.parts)?
        }
        if let Some(tools) = &self.flac {
            sink.stage("extracting", 10., 20., "正在提取 FLAC 音轨…");
            tools.extract(
                &plan.source_mkv,
                self.audio.iter().map(|&id| (id, audio::source(dir, id))),
                cancel,
                sink,
            )?;
            for (i, &id) in self.audio.iter().enumerate() {
                let start = index.tracks[id]
                    .first
                    .ok_or_else(|| matroska::invalid("FLAC 音轨没有起点"))?;
                let pct = |n: usize| 20. + 20. * n as f64 / self.audio.len() as f64;
                sink.stage("audio", pct(i), pct(i + 1), "正在无损分割 FLAC 音轨…");
                self.encoded.push(audio::encode_track(
                    &tools.flac,
                    dir,
                    &self.header.tracks[id],
                    start,
                    &self.parts,
                    cancel,
                    |p| sink.splitting((p * 100.) as u8),
                )?);
            }
        }
        for (i, &id) in self.subs.iter().enumerate() {
            let start = if self.flac.is_some() { 40. } else { 10. };
            let pct = |n: usize| start + (45. - start) * n as f64 / self.subs.len() as f64;
            sink.stage("subtitles", pct(i), pct(i + 1), "正在调整跨段字幕…");
            self.counts.push(subtitles::prepare(
                &plan.source_mkv,
                dir,
                &self.header.tracks[id],
                &index.tracks[id],
                &self.parts,
                cancel,
            )?);
        }
        Ok(())
    }

    /// With a video, mkvmerge's "+range" can subtract up to one audio packet
    /// from the next keyframe's time. Stage each video interval separately and
    /// append on the video clock. The plan stays unchanged for reporting.
    pub fn split_spec(&self, plan: &MkvSplitPlan) -> String {
        if !self.active() || self.clock || !plan.segments.iter().any(|s| s.ranges.len() > 1) {
            return plan.parts_spec.clone();
        }
        let mut spec = Vec::new();
        for part in &self.parts {
            for (i, &(a, b)) in part.ranges.iter().enumerate() {
                let start = if a == 0 {
                    String::new()
                } else {
                    super::apply::format_chapter_time_ns(a)
                };
                let end = if part.through_end && i + 1 == part.ranges.len() {
                    String::new()
                } else {
                    super::apply::format_chapter_time_ns(b)
                };
                if start.is_empty() && end.is_empty() {
                    return plan.parts_spec.clone();
                }
                spec.push(format!("{start}-{end}"));
            }
        }
        spec.join(",")
    }

    pub fn files_per_part(&self, seg: usize) -> usize {
        if self.active() && !self.clock {
            self.parts[seg].ranges.len()
        } else {
            1
        }
    }

    pub fn configure_split(&self, cmd: &mut Command, plan: &MkvSplitPlan, dir: &Path) {
        cmd.args(packetizer_args(&self.header));
        if self.active() {
            let mut order: Vec<_> = self.kept.iter().map(|id| format!("0:{id}")).collect();
            if self.clock {
                order.push("1:0".into());
            }
            cmd.arg("--track-order").arg(order.join(","));
            for (ids, flag) in [
                (&self.audio, "--audio-tracks"),
                (&self.subs, "--subtitle-tracks"),
            ] {
                if !ids.is_empty() {
                    cmd.arg(flag).arg(format!(
                        "!{}",
                        ids.iter()
                            .map(usize::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    ));
                }
            }
        }
        cmd.arg(&plan.source_mkv);
        if self.clock {
            cmd.arg(dir.join("markers.mks"));
        }
    }

    fn mux(
        &self,
        merge: &Path,
        dir: &Path,
        bases: &[PathBuf],
        seg: usize,
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<Command, String> {
        let stage = matroska::header(&bases[0])?;
        if stage.tracks.len() != self.kept.len() + usize::from(self.clock)
            || self
                .kept
                .iter()
                .zip(&stage.tracks)
                .any(|(&id, t)| self.header.tracks[id].codec != t.codec)
        {
            return Err(verify_error("中间文件轨道数量或顺序与原文件不符"));
        }
        let mut order = Vec::new();
        let mut inputs = Vec::new();
        for track in &self.header.tracks {
            if let Some(pos) = self.kept.iter().position(|&id| id == track.id) {
                order.push(format!("0:{pos}"));
            } else {
                inputs.push(track);
                order.push(format!("{}:0", bases.len() + inputs.len() - 1));
            }
        }
        let mut cmd = Command::new(merge);
        configure_mkvmerge_locale(&mut cmd);
        cmd.args(packetizer_args(&stage));
        cmd.arg("-o")
            .arg(output)
            .arg("--track-order")
            .arg(order.join(","));
        if self.clock {
            cmd.arg("--subtitle-tracks")
                .arg(format!("!{}", self.kept.len()));
            if !self.subs.is_empty() {
                cmd.arg("--timestamp-scale").arg("1000000");
            }
        }
        cmd.arg(&bases[0]);
        if bases.len() > 1 {
            cmd.arg("--append-mode").arg("track");
            let mut residue = vec![0i128; stage.tracks.len()];
            for (i, files) in bases.windows(2).enumerate() {
                cancelled(cancel)?;
                let h = matroska::header(&files[0])?;
                let stats = matroska::scan(&files[0], &h, cancel, |_| {})?;
                let (a, b) = self.parts[seg].ranges[i];
                cmd.arg("+").arg("--no-attachments").arg("--no-global-tags");
                // Appending tracks independently avoids shifting video and chapters by
                // an audio packet. Restore the original delay of copied audio packets.
                for t in &stage.tracks {
                    let s = stats
                        .tracks
                        .get(t.id)
                        .ok_or_else(|| verify_error("待拼接的轨道不完整"))?;
                    if !matches!(t.kind, 1 | 2) || s.end == 0 || t.default_ns == 0 {
                        continue;
                    }
                    let change = residue[t.id] + i128::from(b - a) - i128::from(s.end);
                    let ms = (change + change.signum() * 500_000) / 1_000_000;
                    if ms != 0 {
                        cmd.arg("--sync").arg(format!("{}:{ms}", t.id));
                    }
                    residue[t.id] = change - ms * 1_000_000;
                }
                cmd.arg(&files[1]);
            }
        }
        for t in inputs {
            if let Some(n) = self.audio.iter().position(|&id| id == t.id) {
                let delay = self.encoded[n][seg].offset_ns;
                if delay > 0 {
                    cmd.arg("--sync")
                        .arg(format!("0:{}", delay.saturating_add(500_000) / 1_000_000));
                }
                if !t.language.is_empty() {
                    cmd.arg("--language").arg(format!("0:{}", t.language));
                }
                if !t.name.is_empty() {
                    cmd.arg("--track-name").arg(format!("0:{}", t.name));
                }
                for ((_, flag, default), value) in FLAGS.iter().zip(t.flags) {
                    if value != *default || *flag == "--default-track-flag" {
                        cmd.arg(flag).arg(format!("0:{}", u8::from(value)));
                    }
                }
                cmd.arg(&self.encoded[n][seg].file);
            } else {
                cmd.arg(subtitles::path(dir, seg, t.id));
            }
        }
        Ok(cmd)
    }

    pub fn finish(
        &mut self,
        merge: &Path,
        bases: Vec<PathBuf>,
        seg: usize,
        cancel: &AtomicBool,
        sink: &mut ProgressSink<'_>,
    ) -> Result<PathBuf, String> {
        cancelled(cancel)?;
        let dir = bases[0]
            .parent()
            .ok_or_else(|| verify_error("临时目录不可用"))?;
        let protect = self.restart.is_some() && self.parts[seg].ranges[0].0 != 0;
        if !self.active() && !protect {
            return Ok(bases.into_iter().next().expect("validated split input"));
        }
        let per = 29. / self.parts.len() as f64;
        let start = 70. + per * seg as f64;
        let file = if self.active() {
            let output = dir.join(format!("verified-{seg}.mkv"));
            let mut cmd = self.mux(merge, dir, &bases, seg, &output, cancel)?;
            let end = start + per * if protect { 0.5 } else { 0.65 };
            sink.stage("remuxing", start, end, "正在封装分段…");
            let result = run_tool(&mut cmd, "mkvmerge", cancel, sink)?;
            self.warnings.extend(
                result
                    .warnings
                    .into_iter()
                    .take(MAX_WARNING_LINES.saturating_sub(self.warnings.len())),
            );
            for base in &bases {
                fs::remove_file(base).map_err(verify_error)?;
            }
            output
        } else {
            bases[0].clone()
        };
        // Reuse the TrueHD audit's index. Verify FLAC samples and subtitle
        // payloads in the actual deliverable, even after the extra mux.
        let (output, h, index) = if let Some(source) = self.restart.as_mut().filter(|_| protect) {
            let target = truehd::Target {
                file,
                segment: seg,
                cut: self.parts[seg].ranges[0].0,
            };
            source.protect(merge, target, cancel, sink, &mut self.warnings)?
        } else {
            sink.stage(
                "verifying",
                start + per * 0.65,
                start + per,
                "正在校验轨道和采样…",
            );
            let h = matroska::header(&file)?;
            let index = matroska::scan(&file, &h, cancel, |_| {})?;
            (file, h, index)
        };
        if h.tracks.len() != self.header.tracks.len() {
            return Err(verify_error("输出轨道数量不符"));
        }
        for (src, dst) in self.header.tracks.iter().zip(&h.tracks) {
            if src.kind != dst.kind
                || src.codec != dst.codec
                || src.flags != dst.flags
                || src.name != dst.name
            {
                return Err(verify_error(format!(
                    "轨道 {} 的类型、顺序、标记或名称发生变化",
                    src.id + 1
                )));
            }
        }
        let shift = self.true_hd_lead(seg).unwrap_or(0);
        self.verify_timing(&index, seg, shift)?;
        for &id in &self.subs {
            let sidecar = subtitles::path(dir, seg, id);
            subtitles::verify(
                &output,
                &sidecar,
                &h.tracks[id],
                &index.tracks[id],
                shift,
                cancel,
            )?;
            fs::remove_file(sidecar).map_err(verify_error)?;
        }
        if let Some(tools) = &self.flac {
            let check = |id| dir.join(format!("check-{id}.flac"));
            tools.extract(
                &output,
                self.audio.iter().map(|&id| (id, check(id))),
                cancel,
                sink,
            )?;
            for (n, &id) in self.audio.iter().enumerate() {
                let file = check(id);
                audio::verify(&tools.flac, &file, &self.encoded[n][seg].info, cancel)?;
                fs::remove_file(file).map_err(verify_error)?;
                fs::remove_file(&self.encoded[n][seg].file).map_err(verify_error)?;
            }
        }
        Ok(output)
    }

    fn verify_timing(&self, index: &Index, seg: usize, shift: u64) -> Result<(), String> {
        let part = &self.parts[seg];
        if index.anchor_frames() != part.frames {
            return Err(verify_error(format!(
                "第 {} 段的视频帧数与关键帧范围不符（{} / {}）",
                seg + 1,
                index.anchor_frames(),
                part.frames
            )));
        }
        for &(frame, expected) in &part.joins {
            let pos = index.keys.partition_point(|&(_, n)| n < frame);
            if index.keys.get(pos).is_none_or(|&(ns, n)| {
                n != frame || ns.abs_diff(expected.saturating_add(shift)) > 1_000_000
            }) {
                return Err(verify_error(format!(
                    "第 {} 段的拼接点与原片时间不符",
                    seg + 1
                )));
            }
        }
        for (n, &id) in self.audio.iter().enumerate() {
            let info = &self.encoded[n][seg].info;
            if info.fixed_block.is_some_and(|block| {
                info.samples.div_ceil(u64::from(block)) != index.tracks[id].frames
            }) {
                return Err(verify_error(format!(
                    "第 {} 段音轨 {} 封装后的 FLAC 帧数不符",
                    seg + 1,
                    id + 1
                )));
            }
            if index.tracks[id].first.is_none_or(|ns| {
                ns.abs_diff(self.encoded[n][seg].offset_ns.saturating_add(shift)) > 1_000_000
            }) {
                return Err(verify_error(format!(
                    "第 {} 段音轨 {} 起点与原片不符",
                    seg + 1,
                    id + 1
                )));
            }
        }
        for (n, &id) in self.subs.iter().enumerate() {
            let stats = &index.tracks[id];
            if stats.packets.len() != self.counts[n][seg]
                || stats.end
                    > part
                        .duration()
                        .saturating_add(shift)
                        .saturating_add(1_000_000)
            {
                return Err(verify_error(format!(
                    "第 {} 段字幕轨 {} 数量或结束时间不符",
                    seg + 1,
                    id + 1
                )));
            }
        }
        Ok(())
    }
}
