//! Sample-accurate FLAC cuts with one bounded PCM stream per source track.
//! The main thread always owns the children (including during a blocked read or
//! write). A scoped worker only owns the pipe ends; killing both sides unblocks it.

mod framing;

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::timeline::Part;
use super::{cancelled, coded, codes, hidden, ChildKillGuard, MKVMERGE_TIMEOUT};

fn audio_error(message: impl std::fmt::Display) -> String {
    coded(
        codes::MKV_SPLIT_AUDIO_FAILED,
        format!("FLAC 无损分割失败：{message}"),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StreamInfo {
    pub rate: u32,
    pub channels: u8,
    pub bits: u8,
    pub samples: u64,
    pub fixed_block: Option<u16>,
    pub md5: [u8; 16],
}

impl StreamInfo {
    pub(super) fn parse(bytes: &[u8; 42]) -> Result<Self, String> {
        if &bytes[..4] != b"fLaC" || bytes[4] & 0x7f != 0 || bytes[5..8] != [0, 0, 34] {
            return Err(audio_error("缺少有效的 FLAC STREAMINFO"));
        }
        let word = u64::from_be_bytes(bytes[18..26].try_into().unwrap());
        let min = u16::from_be_bytes([bytes[8], bytes[9]]);
        let max = u16::from_be_bytes([bytes[10], bytes[11]]);
        let info = Self {
            fixed_block: (min != 0 && min == max).then_some(min),
            rate: (word >> 44) as u32,
            channels: ((word >> 41) & 7) as u8 + 1,
            bits: ((word >> 36) & 31) as u8 + 1,
            samples: word & 0x0f_ffff_ffff,
            md5: bytes[26..].try_into().unwrap(),
        };
        if info.rate == 0 || !matches!(info.bits, 8 | 16 | 24 | 32) {
            return Err(audio_error(format!(
                "暂不支持 {} Hz / {} 位的 FLAC 采样格式",
                info.rate, info.bits
            )));
        }
        Ok(info)
    }

    pub fn read(path: &Path) -> Result<Self, String> {
        let mut header = [0; 42];
        File::open(path)
            .and_then(|mut f| f.read_exact(&mut header))
            .map_err(audio_error)?;
        Self::parse(&header)
    }
    fn width(&self) -> u64 {
        u64::from(self.channels) * u64::from(self.bits / 8)
    }
    fn sample(&self, ns: u64) -> u64 {
        let n = ((u128::from(ns) * u128::from(self.rate) + 500_000_000) / 1_000_000_000) as u64;
        if self.samples == 0 {
            n
        } else {
            n.min(self.samples)
        }
    }
}

#[derive(Debug)]
pub(super) struct Encoded {
    pub info: StreamInfo,
    pub offset_ns: u64,
    pub file: PathBuf,
}

pub(super) fn source(dir: &Path, id: usize) -> PathBuf {
    dir.join(format!("source-{id}.flac"))
}
pub(super) fn path(dir: &Path, seg: usize, id: usize) -> PathBuf {
    dir.join(format!("audio-{seg}-{id}.flac"))
}

#[derive(Debug, PartialEq, Eq)]
struct Span {
    start: u64,
    end: Option<u64>,
}

fn spans(part: &Part, origin: u64, info: &StreamInfo) -> Result<(Vec<Span>, u64), String> {
    let mut spans = Vec::new();
    let mut base = 0;
    let mut offset = 0;
    for (i, &(from, to)) in part.ranges.iter().enumerate() {
        let start = info.sample(from.saturating_sub(origin));
        let end = if part.through_end && i + 1 == part.ranges.len() {
            (info.samples != 0).then_some(info.samples)
        } else {
            Some(info.sample(to.saturating_sub(origin)))
        };
        if end.is_none_or(|end| end > start) {
            if spans.is_empty() {
                offset = base + origin.saturating_sub(from);
            }
            spans.push(Span { start, end });
        }
        base += to - from;
    }
    if spans.is_empty() {
        return Err(audio_error(
            "这一段没有可用的 FLAC 采样，请检查音轨起点和切点",
        ));
    }
    Ok((spans, offset))
}

struct Process {
    guard: ChildKillGuard,
    errors: thread::JoinHandle<String>,
}

impl Process {
    fn spawn(command: &mut Command) -> Result<Self, String> {
        hidden(command);
        let mut guard = ChildKillGuard::new(
            command
                .stderr(Stdio::piped())
                .spawn()
                .map_err(audio_error)?,
        );
        let mut stderr = guard.child_mut().stderr.take().unwrap();
        let errors = thread::Builder::new()
            .spawn(move || {
                let mut bytes = Vec::new();
                let _ = stderr.by_ref().take(8192).read_to_end(&mut bytes);
                let _ = io::copy(&mut stderr, &mut io::sink());
                String::from_utf8_lossy(&bytes).trim().to_string()
            })
            .map_err(audio_error)?;
        Ok(Self { guard, errors })
    }
    fn stop(&mut self) {
        let child = self.guard.child_mut();
        let _ = child.kill();
        let _ = child.wait();
    }
    fn finish(mut self, cancel: &AtomicBool) -> Result<(), String> {
        let deadline = Instant::now() + MKVMERGE_TIMEOUT;
        let status = loop {
            cancelled(cancel)?;
            if let Some(status) = self.guard.child_mut().try_wait().map_err(audio_error)? {
                break status;
            }
            if Instant::now() > deadline {
                return Err(audio_error("等待 flac 超时"));
            }
            thread::sleep(Duration::from_millis(15));
        };
        self.guard.disarm();
        if !status.success() {
            let reason = if self.errors.is_finished() {
                self.errors.join().unwrap_or_default()
            } else {
                String::new()
            };
            return Err(audio_error(format!("flac {status} {reason}")));
        }
        Ok(())
    }
}

fn decoder(tool: &Path, input: &Path) -> Result<Process, String> {
    Process::spawn(
        Command::new(tool)
            .args([
                "--silent",
                "--decode",
                "--stdout",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
            ])
            .arg(input)
            .stdin(Stdio::null())
            .stdout(Stdio::piped()),
    )
}

fn encoder(tool: &Path, output: &Path, info: &StreamInfo) -> Result<Process, String> {
    // A seekable output lets flac write the final sample count and MD5 even for
    // an open-ended input stream. No WAV intermediate or 4 GiB size limit.
    Process::spawn(
        Command::new(tool)
            .args([
                "--silent",
                "--verify",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                "--no-padding",
                "--no-seektable",
            ])
            .arg(format!("--channels={}", info.channels))
            .arg(format!("--bps={}", info.bits))
            .arg(format!("--sample-rate={}", info.rate))
            .arg("-o")
            .arg(output)
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::null()),
    )
}

pub(super) fn verify(
    tool: &Path,
    file: &Path,
    expected: &StreamInfo,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let verify = |reason: String| coded(codes::MKV_SPLIT_VERIFY_FAILED, reason);
    if StreamInfo::read(file).map_err(verify)? != *expected {
        return Err(verify(
            "重新封装后的 FLAC 轨道信息或音频摘要不一致".to_string(),
        ));
    }
    Process::spawn(
        Command::new(tool)
            .args(["--silent", "--test"])
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null()),
    )?
    .finish(cancel)
    .map_err(|e| cancelled(cancel).err().unwrap_or_else(|| verify(e)))
}

/// Absolute sample cursor, shared between all output files of one track.
struct Pcm {
    input: std::sync::Mutex<ChildStdout>,
    width: u64,
    position: AtomicU64,
}

impl Pcm {
    fn through(
        &self,
        end: Option<u64>,
        src: &mut impl Read,
        output: &mut impl Write,
    ) -> io::Result<u64> {
        let mut remaining = match end {
            Some(stop) => stop
                .checked_sub(self.position.load(Ordering::Relaxed))
                .and_then(|frames| frames.checked_mul(self.width))
                .ok_or_else(|| io::Error::other("invalid FLAC sample interval"))?,
            None => u64::MAX,
        };
        let mut buf = [0; 64 * 1024];
        let mut written = 0u64;
        let start = self.position.load(Ordering::Relaxed);
        while remaining > 0 {
            let limit = remaining.min(buf.len() as u64) as usize;
            let count = src.read(&mut buf[..limit])?;
            if count == 0 {
                if written % self.width != 0 || end.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated FLAC stream",
                    ));
                }
                break;
            }
            output.write_all(&buf[..count])?;
            written += count as u64;
            remaining -= count as u64;
            self.position
                .store(start + written / self.width, Ordering::Relaxed);
        }
        Ok(written / self.width)
    }

    fn direct(&self, spans: &[Span], mut output: Option<ChildStdin>) -> io::Result<u64> {
        let mut stream = self
            .input
            .lock()
            .map_err(|_| io::Error::other("decoder lock"))?;
        let mut source = &mut *stream;
        let Some(writer) = output.as_mut() else {
            // Drain even an unselected tail. The decoder checks frame CRCs and
            // (when present) the original STREAMINFO MD5 at EOF.
            return self.through(None, &mut source, &mut io::sink());
        };
        let mut written = 0;
        for span in spans {
            self.through(Some(span.start), &mut source, &mut io::sink())?;
            written += self.through(span.end, &mut source, writer)?;
        }
        Ok(written)
    }

    fn pump(
        &self,
        spans: &[Span],
        decoder: &mut Process,
        mut encoder: Option<&mut Process>,
        cancel: &AtomicBool,
        progress: &mut impl FnMut(u64),
    ) -> Result<u64, String> {
        let output = encoder
            .as_mut()
            .and_then(|p| p.guard.child_mut().stdin.take());
        watch_pipe(
            decoder,
            encoder,
            cancel,
            &self.position,
            progress,
            move || self.direct(spans, output).map_err(audio_error),
        )
    }
}

/// The worker owns only the pipe ends. The controller can interrupt a blocked
/// read or write on either side, including the 32-bit frame analysis pass.
fn watch_pipe<T: Send>(
    child: &mut Process,
    mut writer: Option<&mut Process>,
    cancel: &AtomicBool,
    position: &AtomicU64,
    mut progress: impl FnMut(u64),
    task: impl FnOnce() -> Result<T, String> + Send,
) -> Result<T, String> {
    thread::scope(|scope| {
        let worker = thread::Builder::new()
            .spawn_scoped(scope, task)
            .map_err(audio_error)?;
        let mut last = position.load(Ordering::Relaxed);
        let mut changed = Instant::now();
        while !worker.is_finished() {
            if cancel.load(Ordering::Relaxed) || changed.elapsed() > MKVMERGE_TIMEOUT {
                child.stop();
                if let Some(enc) = writer.as_mut() {
                    enc.stop();
                }
                let _ = worker.join();
                cancelled(cancel)?;
                return Err(audio_error("flac 数据流超时"));
            }
            let now = position.load(Ordering::Relaxed);
            if now != last {
                changed = Instant::now();
                last = now;
                progress(now);
            }
            thread::sleep(Duration::from_millis(20));
        }
        worker.join().map_err(|_| audio_error("音频处理线程异常"))?
    })
}

pub(super) fn encode_track(
    tool: &Path,
    dir: &Path,
    track: &super::matroska::Track,
    origin: u64,
    parts: &[Part],
    cancel: &AtomicBool,
    mut progress: impl FnMut(f64),
) -> Result<Vec<Encoded>, String> {
    let id = track.id;
    let input = source(dir, id);
    let info = StreamInfo::read(&input)?;
    let mut decoder = decoder(tool, &input)?;
    let stream = decoder.guard.child_mut().stdout.take().unwrap();
    let pcm = Pcm {
        input: std::sync::Mutex::new(stream),
        width: info.width(),
        position: AtomicU64::new(0),
    };
    let mut records = Vec::with_capacity(parts.len());
    let estimate = if info.samples != 0 {
        info.samples
    } else {
        info.sample(
            parts
                .last()
                .and_then(|p| p.ranges.last())
                .map_or(1, |r| r.1)
                .saturating_sub(origin),
        )
        .max(1)
    };
    let mut notify = |n: u64| progress((n as f64 / estimate as f64).min(1.0));
    for (i, part) in parts.iter().enumerate() {
        cancelled(cancel)?;
        let (ranges, offset_ns) = spans(part, origin, &info)?;
        let output = path(dir, i, id);
        let mut enc = encoder(tool, &output, &info)?;
        let samples = pcm.pump(&ranges, &mut decoder, Some(&mut enc), cancel, &mut notify)?;
        enc.finish(cancel)?;
        let result = StreamInfo::read(&output)?;
        if samples == 0
            || samples != result.samples
            || result.md5 == [0; 16]
            || (result.rate, result.channels, result.bits) != (info.rate, info.channels, info.bits)
        {
            return Err(audio_error(format!(
                "第 {} 段音轨 {} 的采样数、位深、声道或校验和无效",
                i + 1,
                id + 1
            )));
        }
        let file = if result.bits == 32 {
            let mka = output.with_extension("mka");
            let uid = if track.uid == 0 {
                track.number
            } else {
                track.uid
            };
            framing::wrap(tool, &output, &mka, &result, uid, cancel)?;
            std::fs::remove_file(&output).map_err(audio_error)?;
            mka
        } else {
            output
        };
        records.push(Encoded {
            info: result,
            offset_ns,
            file,
        });
    }
    pcm.pump(&[], &mut decoder, None, cancel, &mut notify)?;
    decoder.finish(cancel)?;
    if info.samples != 0 && pcm.position.load(Ordering::Relaxed) != info.samples {
        return Err(audio_error("解码采样数与源轨道不符"));
    }
    std::fs::remove_file(input).map_err(audio_error)?;
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stereo() -> StreamInfo {
        StreamInfo {
            rate: 44100,
            bits: 16,
            channels: 2,
            samples: 176400,
            fixed_block: Some(4096),
            md5: [1; 16],
        }
    }
    #[test]
    fn delayed_audio_uses_one_shared_boundary() {
        let info = stereo();
        let first = Part {
            ranges: vec![(0, 2_000_000_000)],
            through_end: false,
            frames: 0,
            joins: vec![],
        };
        let last = Part {
            ranges: vec![(2_000_000_000, 4_120_000_000)],
            through_end: true,
            frames: 0,
            joins: vec![],
        };
        assert_eq!(
            spans(&first, 120_000_000, &info).unwrap(),
            (
                vec![Span {
                    start: 0,
                    end: Some(82908)
                }],
                120_000_000
            )
        );
        assert_eq!(
            spans(&last, 120_000_000, &info).unwrap(),
            (
                vec![Span {
                    start: 82908,
                    end: Some(176400)
                }],
                0
            )
        );
    }
    #[test]
    fn open_end_with_unknown_stream_length_and_non_contiguous_ranges() {
        let info = StreamInfo {
            samples: 0,
            ..stereo()
        };
        let part = Part {
            ranges: vec![(500_000_000, 1_001_000_000), (2_002_000_000, 4_000_000_000)],
            through_end: true,
            frames: 0,
            joins: vec![],
        };
        assert_eq!(
            spans(&part, 0, &info).unwrap().0,
            [
                Span {
                    start: 22050,
                    end: Some(44144)
                },
                Span {
                    start: 88288,
                    end: None
                }
            ]
        );
    }
    #[test]
    fn refuses_non_flac_and_missing_streaminfo() {
        assert!(StreamInfo::parse(&[0; 42]).is_err());
        let mut data = [0; 42];
        data[..8].copy_from_slice(b"fLaC\x80\x00\x00\x22");
        assert!(StreamInfo::parse(&data).is_err());
    }
}
