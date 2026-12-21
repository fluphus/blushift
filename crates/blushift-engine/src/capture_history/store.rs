//! Per-job files keep concurrent desktop and headless writers independent.
//! No image data, command lines, logs, tokens, serial numbers or mutable inputs.
use super::Capture;
use crate::deps::env::ProbeEnv;
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAX_RECORD: u64 = 2 * 1024 * 1024;
const MAX_RECENT: usize = 250;

pub(super) fn root() -> PathBuf {
    let env = ProbeEnv::from_process();
    env.blushift_root()
        .unwrap_or_else(|| env.portable_data_dir())
        .join("capture-history")
}

pub(super) fn regular_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_file())
}

pub(super) fn key(job: &str) -> io::Result<String> {
    if job.is_empty()
        || job.len() > 128
        || !job.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job id",
        ));
    }
    Ok(format!("capture-{job}.json"))
}

pub(super) fn directory(root: &Path) -> io::Result<bool> {
    match root.symlink_metadata() {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid history folder",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn save(root: &Path, record: &Capture) -> io::Result<()> {
    save_at(root, record, None)
}

fn save_at(
    root: &Path,
    record: &Capture,
    modified: Option<std::time::SystemTime>,
) -> io::Result<()> {
    let name = key(&record.job_id)?;
    let bytes = serde_json::to_vec(record)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(io::Error::other("capture record exceeds limit"));
    }
    if !directory(root)? {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(root)?;
        directory(root)?;
    }
    let file = root.join(&name);
    let tmp = root.join(format!(".{name}-{}.tmp", std::process::id()));
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut stream = open.open(&tmp)?;
    let result = (|| {
        stream.write_all(&bytes)?;
        if let Some(original) = modified {
            stream.set_modified(original)?;
        }
        stream.sync_all()?;
        drop(stream);
        fs::rename(&tmp, file)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub(super) fn read(root: &Path, job: &str) -> io::Result<Capture> {
    let path = root.join(key(job)?);
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > MAX_RECORD {
        return Err(io::Error::other("invalid history record"));
    }
    let record: Capture = serde_json::from_reader(fs::File::open(&path)?.take(MAX_RECORD))?;
    if record.job_id != job || record.version != 1 {
        return Err(io::Error::other("invalid history version or id"));
    }
    Ok(record)
}

pub(super) fn list(root: &Path) -> io::Result<Vec<Capture>> {
    if !directory(root)? {
        return Ok(Vec::new());
    }
    let mut files: Vec<_> = fs::read_dir(root)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let job = name
                .strip_prefix("capture-")?
                .strip_suffix(".json")?
                .to_string();
            if !entry.file_type().ok()?.is_file() || key(&job).is_err() {
                return None;
            }
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, job, meta.len()))
        })
        .collect();
    files.sort_unstable_by(|a, b| b.cmp(a));
    let mut records = Vec::new();
    let mut total = 0u64;
    for (_, job, len) in files.into_iter().take(MAX_RECENT) {
        if len > MAX_RECORD {
            continue;
        }
        if total + len > 12 * 1024 * 1024 {
            break;
        }
        total += len;
        // A malformed record cannot prevent recovery of the remaining jobs.
        if let Ok(record) = read(root, &job) {
            records.push(record);
        }
    }
    Ok(records)
}

// Publishing a new capture is independent. Updates and removal of an existing
// receipt must agree across desktop, CLI and server processes, even on Windows
// where the JSON is atomically replaced and cannot itself serve as a lock.
fn mutation_lock(root: &Path) -> io::Result<fs::File> {
    let path = root.join(".mutations.lock");
    if path.symlink_metadata().is_ok_and(|meta| !meta.is_file()) {
        return Err(io::Error::other("invalid history lock"));
    }
    let mut open = fs::OpenOptions::new();
    open.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let file = open.open(path)?;
    // Concurrent chapter edits hold the lock only while merging one small
    // JSON receipt. Give a competing writer time to publish, but do not let
    // a stalled configuration volume block the caller indefinitely.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) fn update(
    root: &Path,
    id: &str,
    edit: impl FnOnce(&mut Capture) -> bool,
) -> io::Result<()> {
    if !directory(root)? {
        return Ok(());
    }
    let _lock = mutation_lock(root)?;
    // Read again under the lock. Never restore a receipt the user just forgot,
    // or replace changes to another episode from a concurrent chapter edit.
    let mut record = match read(root, id) {
        Ok(current) => current,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if edit(&mut record) {
        let original = root.join(key(id)?).symlink_metadata()?.modified()?;
        save_at(root, &record, Some(original))?;
    }
    Ok(())
}

pub(super) fn forget(root: &Path, id: &str) -> io::Result<()> {
    let path = root.join(key(id)?);
    if !directory(root)? {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let _lock = mutation_lock(root)?;
    if !regular_file(&path) {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    // Never act on a destination or a file path stored in the record.
    fs::remove_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_writers_reopen_and_forget_only_one_record() {
        let root = std::env::temp_dir().join(format!(
            "bs-capture-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let video = root.join("keep.mkv");
        fs::write(&video, b"untouched").unwrap();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let root = &root;
                let video = &video;
                scope.spawn(move || {
                    let row = Capture {
                        version: 1,
                        job_id: format!("bd-{i}"),
                        destination: Some(video.display().to_string()),
                        ..Default::default()
                    };
                    save(root, &row).unwrap();
                });
            }
        });
        fs::write(root.join("capture-bad.json"), b"truncated").unwrap();
        assert_eq!(list(&root).unwrap().len(), 8);
        // Force all writers to contend for a single receipt. Each one must
        // re-read the earlier edits instead of dropping one or overwriting it.
        let gate = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            let guard = mutation_lock(&root).unwrap();
            for id in 0..4 {
                let root = &root;
                let gate = &gate;
                scope.spawn(move || {
                    gate.wait();
                    update(root, "bd-2", |row| {
                        row.title_ids.push(id);
                        true
                    })
                    .unwrap();
                });
            }
            gate.wait();
            std::thread::sleep(std::time::Duration::from_millis(40));
            drop(guard);
        });
        let mut ids = read(&root, "bd-2").unwrap().title_ids;
        ids.sort_unstable();
        assert_eq!(ids, [0, 1, 2, 3]);
        assert!(forget(&root, "../keep.mkv").is_err());
        assert!(forget(&root, "").is_err());
        forget(&root, "bd-2").unwrap();
        assert_eq!(list(&root).unwrap().len(), 7);
        assert_eq!(fs::read(&video).unwrap(), b"untouched");
        #[cfg(unix)]
        {
            let link = root.join("capture-alias.json");
            std::os::unix::fs::symlink(&video, &link).unwrap();
            assert!(forget(&root, "alias").is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
