use super::crypto::{DiscKey, MAX_DKEY_FILE_BYTES, parse_disc_key};
use super::ps3_image::KeyProbe;
use super::ps3_workflow::check_cancel;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const REDUMP: &str = "http://redump.org/keys/ps3/";
const MAX_ARCHIVE: u64 = 8 * 1024 * 1024;
const MAX_CANDIDATES: usize = 20_000;
const INVALID: &str = "[PS3_KEY_ARCHIVE] 无法读取 Redump 密钥 ZIP 或超过安全上限";
const FETCH_ERROR: &str = "[PS3_KEY_NETWORK] 无法获取 Redump 公开快照，请检查网络或改用本地密钥";
const DIR_ERROR: &str = "[PS3_KEY_DIRECTORY] 无法读取本地密钥目录";
const LIMIT: &str = "[PS3_KEY_LIMIT] 本地密钥目录或候选数量超过上限";

fn read_bounded(mut input: impl Read, max: u64, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    let mut buffer = [0; 16384];
    loop {
        check_cancel(cancel)?;
        let count = input.read(&mut buffer).map_err(|_| INVALID)?;
        if count == 0 {
            return Ok(data);
        }
        if (data.len() + count) as u64 > max {
            return Err(INVALID.into());
        }
        data.extend_from_slice(&buffer[..count]);
    }
}

fn download(cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    check_cancel(cancel)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_per_read(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut response = agent
        .get(REDUMP)
        .header("Accept-Encoding", "identity")
        .call()
        .map_err(|_| FETCH_ERROR)?;
    if response.status().as_u16() != 200 || response.headers().contains_key("Content-Encoding") {
        return Err(FETCH_ERROR.into());
    }
    read_bounded(response.body_mut().as_reader(), MAX_ARCHIVE, cancel)
}

struct Search<'task> {
    probe: KeyProbe,
    cancel: &'task AtomicBool,
    remaining: usize,
}

impl Search<'_> {
    fn candidate(&mut self, input: impl Read) -> Result<Option<DiscKey>, String> {
        self.remaining = self.remaining.checked_sub(1).ok_or(LIMIT)?;
        let bytes = read_bounded(input, MAX_DKEY_FILE_BYTES, self.cancel)?;
        Ok(parse_disc_key(bytes)
            .ok()
            .filter(|key| self.probe.matches(key)))
    }

    fn archive(&mut self, data: Vec<u8>) -> Result<Option<DiscKey>, String> {
        check_cancel(self.cancel)?;
        if data.len() as u64 > MAX_ARCHIVE || !data.starts_with(b"PK\x03\x04") {
            return Err(INVALID.into());
        }
        let mut zip = zip::ZipArchive::new(Cursor::new(data)).map_err(|_| INVALID)?;
        if zip.len() > MAX_CANDIDATES {
            return Err(INVALID.into());
        }
        for index in 0..zip.len() {
            check_cancel(self.cancel)?;
            let entry = zip.by_index(index).map_err(|_| INVALID)?;
            let name = entry.name_raw().to_ascii_lowercase();
            if !entry.is_dir()
                && (name.ends_with(b".dkey") || name.ends_with(b".key"))
                && (16..=128).contains(&entry.size())
                && entry.compressed_size() <= 512
                && let Some(key) = self.candidate(entry)?
            {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }

    fn local(&mut self, dir: &Path) -> Result<Option<DiscKey>, String> {
        if !dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            return Err(DIR_ERROR.into());
        }
        let mut latest = None;
        for (index, item) in fs::read_dir(dir).map_err(|_| DIR_ERROR)?.enumerate() {
            check_cancel(self.cancel)?;
            if index >= MAX_CANDIDATES {
                return Err(LIMIT.into());
            }
            let item = item.map_err(|_| DIR_ERROR)?;
            if !item.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let name = item.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".dkey") || name.ends_with(".key") {
                if item
                    .metadata()
                    .is_ok_and(|meta| meta.len() <= MAX_DKEY_FILE_BYTES)
                    && let Ok(input) = File::open(item.path())
                    && let Some(key) = self.candidate(input)?
                {
                    return Ok(Some(key));
                }
            } else if name.starts_with("sony")
                && name.contains("disc")
                && name.contains("keys")
                && name.ends_with(".zip")
            {
                let modified = item
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .map_err(|_| DIR_ERROR)?;
                latest = latest.max(Some((modified, item.path())));
            }
        }
        if let Some((_, path)) = latest {
            let file = File::open(path).map_err(|_| DIR_ERROR)?;
            return self.archive(read_bounded(file, MAX_ARCHIVE, self.cancel)?);
        }
        Ok(None)
    }
}

pub(super) fn resolve(
    image: &Path,
    directory: Option<&Path>,
    use_redump: bool,
    cancel: &AtomicBool,
) -> Result<(DiscKey, &'static str), String> {
    resolve_with(image, directory, use_redump, cancel, download)
}

fn resolve_with(
    image: &Path,
    directory: Option<&Path>,
    use_redump: bool,
    cancel: &AtomicBool,
    fetch: impl FnOnce(&AtomicBool) -> Result<Vec<u8>, String>,
) -> Result<(DiscKey, &'static str), String> {
    check_cancel(cancel)?;
    let mut search = Search {
        probe: KeyProbe::open(image).map_err(|error| format!("[PS3_KEY_PROBE] {error}"))?,
        remaining: MAX_CANDIDATES,
        cancel,
    };
    if let Some(dir) = directory
        && let Some(key) = search.local(dir)?
    {
        return Ok((key, "local"));
    }
    if use_redump {
        check_cancel(cancel)?;
        search.remaining = MAX_CANDIDATES;
        if let Some(key) = search.archive(fetch(cancel)?)? {
            return Ok((key, "redump"));
        }
    }
    Err("[PS3_KEY_NOT_FOUND] 没有密钥通过本盘加密文件头验证；请检查版本或手动指定 dkey".into())
}

#[cfg(test)]
mod tests {
    use super::super::{test_fixtures::build_synthetic_ps3_udf_iso, test_support::TempDir};
    use super::*;
    use std::io::Write;

    fn synthetic_zip(key: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in [
            ("BCES01584.dkey", &[0; 16][..]),
            ("unrelated.txt", key),
            ("nested/other.KEY", key),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    #[ignore = "downloads the public Redump snapshot over HTTP, in memory only"]
    fn live_redump_archive_is_readable_for_synthetic_disc() {
        let temp = TempDir::new("ps3-live-format");
        let image = temp.path().join("image.iso");
        fs::write(&image, build_synthetic_ps3_udf_iso().image).unwrap();
        let cancel = AtomicBool::new(false);
        let mut search = Search {
            probe: KeyProbe::open(&image).unwrap(),
            cancel: &cancel,
            remaining: MAX_CANDIDATES,
        };
        let snapshot = download(&cancel).unwrap();
        assert!(search.archive(snapshot).unwrap().is_none());
        let count = MAX_CANDIDATES - search.remaining;
        assert!(count > 0);
        eprintln!("Redump archive candidates: {count}");
    }

    #[test]
    fn local_key_or_local_snapshot_wins_without_network() {
        let temp = TempDir::new("ps3-keys-local");
        let fixture = build_synthetic_ps3_udf_iso();
        let image = temp.path().join("image.iso");
        fs::write(&image, fixture.image).unwrap();
        let cancel = AtomicBool::new(false);
        let lookup = || {
            resolve_with(&image, Some(temp.path()), true, &cancel, |_| {
                panic!("unexpected network")
            })
        };
        let file = temp.path().join("no-id.DKEY");
        fs::write(&file, fixture.key).unwrap();
        assert_eq!(lookup().unwrap().1, "local");
        fs::remove_file(file).unwrap();
        fs::write(
            temp.path().join("Sony - Disc Keys.zip"),
            synthetic_zip(&fixture.key),
        )
        .unwrap();
        assert_eq!(lookup().unwrap().1, "local");
    }

    #[test]
    fn falls_back_only_with_permission_and_verifies_bytes_not_names() {
        let temp = TempDir::new("ps3-keys-fallback");
        let fixture = build_synthetic_ps3_udf_iso();
        let image = temp.path().join("image.iso");
        fs::write(&image, fixture.image).unwrap();
        fs::write(temp.path().join("BCES01584.key"), [0; 16]).unwrap();
        let cancel = AtomicBool::new(false);
        let offline = resolve_with(&image, Some(temp.path()), false, &cancel, |_| {
            panic!("unexpected network")
        });
        assert!(offline.unwrap_err().starts_with("[PS3_KEY_NOT_FOUND]"));
        let hex: String = fixture
            .key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let (key, provider) = resolve_with(&image, Some(temp.path()), true, &cancel, |_| {
            Ok(synthetic_zip(hex.as_bytes()))
        })
        .unwrap();
        assert_eq!(provider, "redump");
        assert!(KeyProbe::open(&image).unwrap().matches(&key));
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
        for data in [Vec::new(), b"<html>".to_vec(), b"PK\x03\x04broken".to_vec()] {
            let error = resolve_with(&image, None, true, &cancel, |_| Ok(data)).unwrap_err();
            assert!(error.starts_with("[PS3_KEY_ARCHIVE]"));
        }
        let error =
            resolve_with(&image, None, true, &cancel, |_| Ok(synthetic_zip(&[7; 16]))).unwrap_err();
        assert!(error.starts_with("[PS3_KEY_NOT_FOUND]"));
        fs::write(&image, fixture.plain).unwrap();
        for (cancelled, code) in [
            (false, "[PS3_KEY_PROBE]"),
            (true, "[PS3_WORKFLOW_CANCELLED]"),
        ] {
            let error = resolve_with(&image, None, true, &AtomicBool::new(cancelled), |_| {
                panic!("unexpected network")
            })
            .unwrap_err();
            assert!(error.starts_with(code));
        }
    }
}
