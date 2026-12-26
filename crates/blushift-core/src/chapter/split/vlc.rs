//! VLC 3 reads DiscardPadding as a duration adjustment, but still feeds
//! decoded prefix samples to the output. Its accurate seek path can prime
//! the decoder and discard them. Seeking at the video keyframe itself may
//! jump past the restart AU, so request the gap before that keyframe.
use super::{matroska, MkvSplitOutputFileDto};
use crate::media_access::{append_m3u_entry, encode_segment};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(super) fn seek_target(lead_ns: u64) -> Option<u64> {
    lead_ns.checked_sub(500_000).filter(|&v| v > 0)
}

/// Recover the same VLC seek target for a local or HTTP handoff, even
/// after the MKV has been moved, renamed or separated from its playlist.
/// A regular file, unknown layout or unsupported marker needs no seek.
pub fn vlc_start_for_mkv(path: &Path) -> Option<u64> {
    if !path.extension()?.eq_ignore_ascii_case("mkv") {
        return None;
    }
    matroska::preroll_span(path).and_then(seek_target)
}

fn render(outputs: &[MkvSplitOutputFileDto]) -> Option<String> {
    if !outputs.iter().any(|o| o.vlc_start_ns.is_some()) {
        return None;
    }
    let mut playlist = String::from("#EXTM3U\n");
    for o in outputs {
        // Names are validated single path components. Escape literal '#',
        // '%' and whitespace so they cannot become URI syntax in VLC.
        let url = format!("./{}", encode_segment(&o.file_name));
        append_m3u_entry(&mut playlist, &o.file_name, &url, &[], o.vlc_start_ns);
    }
    Some(playlist)
}

fn save(dir: &Path, data: &[u8]) -> io::Result<PathBuf> {
    // Overwrite permission covers the named MKVs only. Never truncate a
    // pre-existing playlist or follow a link, even on a concurrent export.
    for n in 1..=1000 {
        let name = if n == 1 {
            "Blushift - VLC.m3u8".to_owned()
        } else {
            format!("Blushift - VLC ({n}).m3u8")
        };
        let path = dir.join(name);
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        if let Err(err) = file.write_all(data).and_then(|_| file.flush()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        return Ok(path);
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

pub(super) fn publish(
    dir: &Path,
    outputs: &[MkvSplitOutputFileDto],
    warnings: &mut Vec<String>,
) -> Option<String> {
    let playlist = render(outputs)?;
    match save(dir, playlist.as_bytes()) {
        Ok(path) => Some(path.display().to_string()),
        Err(err) => {
            // All MKVs have been verified and published. Don't fail the
            // export or invite the user to overwrite valid media.
            warnings.push(format!(
                "[MKV_SPLIT_VLC_PLAYLIST] 无法写入 VLC 播放列表：{err}"
            ));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapter::split::sidecar::{field, uint};
    use crate::platform::test_support::temp_root;
    use std::fs;

    fn sample(name: &str, start: Option<u64>) -> MkvSplitOutputFileDto {
        serde_json::from_value(serde_json::json!({
            "index":0, "fileName":name, "path":"/private/ignore-me.mkv",
            "sizeBytes":1, "startNs":0, "vlcStartNs":start
        }))
        .unwrap()
    }

    #[test]
    fn playlist_uses_only_local_names_and_distinct_seek_instructions() {
        assert_eq!(seek_target(0), None);
        assert_eq!(seek_target(1_000_000), Some(500_000));
        assert_eq!(render(&[sample("normal.mkv", None)]), None);
        let text = render(&[
            sample("#曲 1 %2F.mkv", seek_target(104_000_000)),
            sample("next.mkv", None),
        ])
        .unwrap();
        assert_eq!(
            text,
            concat!(
                "#EXTM3U\n#EXTINF:-1,#曲 1 %2F.mkv\n#EXTVLCOPT:start-time=0.103500\n",
                "./%23%E6%9B%B2%201%20%252F.mkv\n#EXTINF:-1,next.mkv\n./next.mkv\n"
            )
        );
    }

    #[test]
    fn never_overwrites_existing_playlists_or_fails_the_media_on_sidecar_error() {
        let dir = temp_root("vlc-sidecar");
        let first = dir.join("Blushift - VLC.m3u8");
        fs::write(&first, b"keep").unwrap();
        let mut warnings = vec![];
        let outputs = [sample("a.mkv", Some(500_000))];
        let path = publish(&dir, &outputs, &mut warnings).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(fs::read_to_string(path).unwrap(), render(&outputs).unwrap());
        assert_eq!(fs::read(&first).unwrap(), b"keep");
        assert!(publish(&first, &outputs, &mut warnings).is_none());
        assert!(warnings[0].contains("MKV_SPLIT_VLC_PLAYLIST"));
        fs::remove_dir_all(dir).unwrap();
    }

    fn mkv(scale: u64, rate: u8, pad: i64, flags: u8) -> Vec<u8> {
        let track = [uint(0xd7, 1), uint(0x83, 2), field(0x86, b"A_TRUEHD")].concat();
        let mut packet = vec![
            0x81, 0, 0, flags, 0x90, 14, 0, 0, 0xf8, 0x72, 0x6f, 0xba, rate,
        ];
        packet.resize(32, 0);
        let mut cluster = uint(0xe7, 0);
        for idx in 0..3 {
            let ticks = (idx * 1_000_000u64 + scale / 2) / scale;
            packet[1..3].copy_from_slice(&(ticks as u16).to_be_bytes());
            let group = [field(0xa1, &packet), field(0x75a2, &pad.to_be_bytes())].concat();
            cluster.extend(field(0xa0, &group));
        }
        let ticks = (3_000_000u64 + scale / 2) / scale;
        packet[1..3].copy_from_slice(&(ticks as u16).to_be_bytes());
        cluster.extend(field(0xa3, &packet));
        let body = [
            field(0x1549a966, &uint(0x2ad7b1, scale)),
            field(0x1654ae6b, &field(0xae, &track)),
            field(0x1f43b675, &cluster),
        ]
        .concat();
        [field(0x1a45dfa3, &[]), field(0x18538067, &body)].concat()
    }

    #[test]
    fn handoff_detects_only_a_complete_marked_prefix_on_the_file_clock() {
        let dir = temp_root("vlc-read");
        let path = dir.join("clip.MKV");
        for (scale, rate, pad) in [
            (1_000_000, 0, 833334),
            (20_832, 0, 833334),
            (1_000_000, 0x80, 907030),
        ] {
            fs::write(&path, mkv(scale, rate, pad, 0)).unwrap();
            assert_eq!(vlc_start_for_mkv(&path), Some(2_500_000));
        }
        let mut damaged = mkv(1_000_000, 0, 833334, 0);
        let sync = damaged
            .windows(4)
            .position(|v| v == [0xf8, 0x72, 0x6f, 0xba])
            .unwrap();
        damaged[sync] = 0;
        for bad in [
            vec![],
            damaged,
            mkv(1_000_000, 0, 0, 0),
            mkv(1_000_000, 0, -833334, 0),
            mkv(1_000_000, 0, 833334, 6),
            mkv(1_000_000, 0x80, 833334, 0),
        ] {
            fs::write(&path, bad).unwrap();
            assert_eq!(vlc_start_for_mkv(&path), None);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
