//! Some MKVToolNix builds with older libFLAC put a complete 32-bit FLAC
//! stream in one block. PCM checks alone cannot detect the lost timestamps.
//! The encoder's own frame analysis supplies exact byte ranges for a temporary
//! Matroska audio track. Never scan the audio for approximate sync patterns.

use super::{audio_error, cancelled, watch_pipe, Process, StreamInfo};
use crate::chapter::split::sidecar::{field, uint, Sidecar};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

fn value(line: &str, key: &str) -> Result<u64, String> {
    line.split_ascii_whitespace()
        .find_map(|v| v.strip_prefix(key))
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| audio_error("flac 没有提供有效的帧信息"))
}

fn entry(info: &StreamInfo, metadata: &[u8], uid: u64) -> Vec<u8> {
    let audio = [
        field(0xb5, &f64::from(info.rate).to_be_bytes()),
        uint(0x9f, u64::from(info.channels)),
        uint(0x6264, u64::from(info.bits)),
    ]
    .concat();
    [
        uint(0xd7, 1),
        uint(0x73c5, uid),
        uint(0x83, 2),
        field(0x86, b"A_FLAC"),
        field(0x63a2, metadata),
        field(0xe1, &audio),
    ]
    .concat()
}

fn write_frames(
    mut analysis: impl BufRead,
    input: &Path,
    output: &Path,
    info: &StreamInfo,
    uid: u64,
    position: &AtomicU64,
) -> Result<(), String> {
    let mut stream = BufReader::new(File::open(input).map_err(audio_error)?);
    let len = stream.get_ref().metadata().map_err(audio_error)?.len();
    let mut sidecar = None;
    let mut offset = 0;
    let mut samples = 0;
    let mut index = 0;
    let mut line = Vec::new();
    let mut frame = Vec::new();
    let ns = |n| {
        ((u128::from(n) * 1_000_000_000 + u128::from(info.rate) / 2) / u128::from(info.rate)) as u64
    };
    loop {
        line.clear();
        let count = analysis
            .by_ref()
            .take(4096)
            .read_until(b'\n', &mut line)
            .map_err(audio_error)?;
        if count == 0 {
            break;
        }
        if count >= 4096 {
            return Err(audio_error("flac 帧信息超长"));
        }
        if !line.starts_with(b"frame=") {
            continue;
        }
        let row = std::str::from_utf8(&line).map_err(audio_error)?;
        let pos = value(row, "offset=")?;
        let bits = value(row, "bits=")?;
        let size = value(row, "blocksize=")?;
        if value(row, "frame=")? != index
            || value(row, "sample_rate=")? != u64::from(info.rate)
            || value(row, "channels=")? != u64::from(info.channels)
            || bits == 0
            || bits % 8 != 0
            || bits / 8 > 8 << 20
            || !(1..=65535).contains(&size)
            || samples + size > info.samples
            || pos > len
            || bits / 8 > len - pos
        {
            return Err(audio_error("FLAC 帧位置或长度无效"));
        }
        if index == 0 {
            if !(42..=1_048_576).contains(&pos) {
                return Err(audio_error("FLAC 元数据长度无效"));
            }
            let mut header = vec![0; pos as usize];
            stream.read_exact(&mut header).map_err(audio_error)?;
            sidecar =
                Some(Sidecar::create(output, 1, &entry(info, &header, uid)).map_err(audio_error)?);
            offset = pos;
        }
        if pos != offset {
            return Err(audio_error("FLAC 帧不连续"));
        }
        frame.resize((bits / 8) as usize, 0);
        stream.read_exact(&mut frame).map_err(audio_error)?;
        sidecar
            .as_mut()
            .unwrap()
            .write(
                ns(samples),
                Some(ns(samples + size) - ns(samples)),
                &frame,
                None,
            )
            .map_err(audio_error)?;
        index += 1;
        samples += size;
        offset += bits / 8;
        position.store(offset, Ordering::Relaxed);
    }
    if samples != info.samples || offset != len || index == 0 {
        return Err(audio_error("FLAC 采样总数或帧长度不符"));
    }
    sidecar.unwrap().finish().map(|_| ()).map_err(audio_error)
}

pub(super) fn wrap(
    tool: &Path,
    input: &Path,
    output: &Path,
    info: &StreamInfo,
    uid: u64,
    cancel: &AtomicBool,
) -> Result<(), String> {
    cancelled(cancel)?;
    let mut analyzer = Process::spawn(
        Command::new(tool)
            .args(["--silent", "--analyze", "--stdout"])
            .arg(input)
            .stdin(Stdio::null())
            .stdout(Stdio::piped()),
    )?;
    let stdout = analyzer.guard.child_mut().stdout.take().unwrap();
    let position = AtomicU64::new(0);
    watch_pipe(
        &mut analyzer,
        None,
        cancel,
        &position,
        |_| {},
        || write_frames(BufReader::new(stdout), input, output, info, uid, &position),
    )?;
    analyzer.finish(cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn analysis_fields_must_be_complete_unsigned_integers() {
        let row =
            "frame=3\toffset=12045\tbits=256\tblocksize=1024\tsample_rate=96000\tchannels=8\r\n";
        assert_eq!(value(row, "offset=").unwrap(), 12045);
        assert_eq!(value(row, "channels=").unwrap(), 8);
        for line in [
            "offset=12x",
            "not-offset=4",
            "offset=-1",
            "offset=18446744073709551616",
        ] {
            assert!(value(line, "offset=").is_err());
        }
    }
}
