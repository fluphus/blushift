//! Durable capture receipts, independent of the desktop archive and of an open UI.
//! The daemon publishes a receipt only after it has finalized the output folder.
mod store;
#[cfg(test)]
mod tests;

use crate::commands::{BdRipLastJobDto, CdLastJobDto, MakemkvBackupLastJobDto};
use crate::disc_guide::{DiscEdition, DiscGuideMatch};
use crate::headless_daemon::HeadlessRunResultDto;
use crate::makemkv::cache::CaptureTable;
use crate::video_meta::episodes::{self, RecordedEpisode};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Capture {
    pub version: u8,
    pub job_id: String,
    pub finished_at: String,
    pub drive: Option<String>,
    pub mode: String,
    pub outcome: String,
    pub origin: String,
    pub name: String,
    pub destination: Option<String>,
    pub files: Vec<Output>,
    pub layout_key: Option<String>,
    pub title_ids: Vec<u32>,
    pub edition: Option<DiscEdition>,
    pub error_code: Option<String>,
    pub decrypted: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Output {
    pub path: String,
    pub size_bytes: Option<u64>,
    pub modified_ms: Option<u64>,
    pub title_id: Option<u32>,
    pub mpls: Option<u32>,
    pub metadata: Option<DiscGuideMatch>,
}

#[derive(Default)]
struct Pending {
    automatic: bool,
    table: Option<CaptureTable>,
    record: Capture,
}

#[derive(Default)]
struct Jobs {
    staging: VecDeque<PathBuf>,
    pending: HashMap<String, Pending>,
}

fn jobs() -> std::sync::MutexGuard<'static, Jobs> {
    static JOBS: OnceLock<Mutex<Jobs>> = OnceLock::new();
    JOBS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn mark_automatic(staging: Option<&Path>) {
    let Some(staging) = staging else {
        return;
    };
    let mut state = jobs();
    if state.staging.len() >= 64 {
        state.staging.pop_front();
    }
    state.staging.push_back(staging.to_owned());
}

pub(crate) fn begin(job_id: &str, mode: &str, path: &Path, table: Option<CaptureTable>) {
    let mut state = jobs();
    let automatic = state
        .staging
        .iter()
        .position(|dir| path == dir || path.starts_with(dir))
        .and_then(|i| state.staging.remove(i))
        .is_some();
    let record = Capture {
        version: 1,
        job_id: job_id.into(),
        mode: mode.to_string(),
        origin: "manual".to_string(),
        name: table
            .as_ref()
            .and_then(|t| {
                t.guide
                    .display_name()
                    .map(str::to_owned)
                    .or_else(|| t.name.clone())
            })
            .unwrap_or_default(),
        edition: table.as_ref().and_then(|t| t.guide.edition.clone()),
        layout_key: table.as_ref().map(|t| t.guide.layout_key.clone()),
        ..Default::default()
    };
    state.pending.insert(
        job_id.to_owned(),
        Pending {
            automatic,
            record,
            table,
        },
    );
}

fn save(record: &Capture) {
    if let Err(error) = store::save(&store::root(), record) {
        crate::logging::record_warn("history", format!("[CAPTURE_HISTORY_WRITE] {error}"));
    }
}

fn complete(job: &str, fill: impl FnOnce(&mut Capture, Option<&CaptureTable>)) {
    let Some(mut pending) = jobs().pending.remove(job) else {
        return;
    };
    fill(&mut pending.record, pending.table.as_ref());
    for output in &mut pending.record.files {
        output.modified_ms = output.metadata_on_disk().as_ref().and_then(modified_ms);
    }
    pending.table = None;
    if pending.automatic {
        jobs().pending.insert(job.into(), pending);
    } else {
        save(&pending.record);
    }
}

fn bind_mkv(record: &mut Capture, last: &BdRipLastJobDto, table: Option<&CaptureTable>) {
    record.drive.clone_from(&last.drive);
    record.destination = Some(last.output_dir.clone());
    record.finished_at.clone_from(&last.finished_at);
    record.error_code = last.error.as_ref().map(|e| e.code.clone());
    let Some(result) = &last.result else {
        record.outcome = "failed".into();
        return;
    };
    record.outcome.clone_from(&result.status);
    let succeeded = result
        .title_attempts
        .iter()
        .filter(|a| a.status == "success")
        .filter_map(|a| a.title_id)
        .collect::<Vec<_>>();
    let named_only = !result.title_attempts.is_empty()
        && result.title_attempts.iter().all(|a| a.title_id.is_some());
    let files: Vec<_> = result
        .outputs
        .iter()
        .filter(|f| f.file_name.to_ascii_lowercase().ends_with(".mkv"))
        .collect();
    for output in &files {
        let single = (files.len() == 1 && succeeded.len() == 1).then(|| succeeded[0]);
        let unique = files
            .iter()
            .filter(|f| f.file_name.eq_ignore_ascii_case(&output.file_name))
            .count()
            == 1;
        let mapped = table.and_then(|table| {
            let mut candidates = table.titles.iter().filter(|t| {
                t.output_name.as_deref().is_some_and(|n| {
                    Path::new(n)
                        .file_name()
                        .is_some_and(|base| base.eq_ignore_ascii_case(&output.file_name))
                })
            });
            let candidate = candidates.next()?;
            (unique
                && candidates.next().is_none()
                && (!named_only || succeeded.contains(&candidate.id)))
            .then_some(candidate.id)
        });
        let id = single.or(mapped);
        let title = table.and_then(|t| t.titles.iter().find(|title| Some(title.id) == id));
        let metadata = table
            .and_then(|t| t.guide.matches.iter().find(|m| Some(m.title_id) == id))
            .cloned();
        record.files.push(Output {
            path: output.path.clone(),
            size_bytes: output.size_bytes,
            modified_ms: None,
            title_id: id,
            mpls: title.and_then(|t| t.source_mpls),
            metadata,
        });
    }
    record.title_ids = if named_only {
        succeeded
    } else {
        record.files.iter().filter_map(|f| f.title_id).collect()
    };
}

/// Split outputs form their own verified set. Never include the source or
/// reuse the parent disc layout for duplicate checks or title assignment.
pub(crate) fn finish_split(
    job_id: &str,
    source: &str,
    destination: &str,
    outputs: &[blushift_core::chapter::split::MkvSplitOutputFileDto],
) {
    if outputs.is_empty() {
        return;
    }
    let mut parts = outputs.iter().collect::<Vec<_>>();
    parts.sort_unstable_by_key(|part| part.index);
    let record = Capture {
        version: 1,
        job_id: job_id.to_owned(),
        mode: "mkv".into(),
        origin: "split".into(),
        outcome: "success".into(),
        finished_at: crate::headless_daemon::now_iso(),
        destination: Some(destination.to_owned()),
        name: Path::new(source)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        files: parts
            .into_iter()
            .map(|part| {
                let mut file = Output {
                    path: part.path.clone(),
                    size_bytes: Some(part.size_bytes),
                    ..Default::default()
                };
                file.modified_ms = file.metadata_on_disk().as_ref().and_then(modified_ms);
                file
            })
            .collect(),
        ..Default::default()
    };
    save(&record);
}

pub(crate) fn finish_mkv(last: &BdRipLastJobDto) {
    complete(&last.job_id, |record, table| bind_mkv(record, last, table));
}

pub(crate) fn finish_backup(last: &MakemkvBackupLastJobDto) {
    complete(&last.job_id, |record, _| {
        record.drive.clone_from(&last.drive);
        record.destination = Some(last.destination.clone());
        record.finished_at.clone_from(&last.finished_at);
        record.decrypted = Some(last.decrypt);
        record.outcome = last
            .result
            .as_ref()
            .map(|r| r.status.clone())
            .unwrap_or_else(|| "failed".into());
        record.error_code = last.error.as_ref().map(|e| e.code.clone());
    });
}

pub(crate) fn finish_cd(last: &CdLastJobDto, cancelled: bool) {
    complete(&last.job_id, |record, _| {
        record.drive = Some(last.drive.clone());
        record.finished_at.clone_from(&last.finished_at);
        record.outcome = if last.ok {
            "success"
        } else if cancelled {
            "cancelled"
        } else {
            "failed"
        }
        .into();
        record.error_code = last.error.as_ref().map(|e| e.code.clone());
        if let Some(report) = &last.result {
            record.destination = Some(report.output_dir.clone());
            record.name = report.album_title.clone().unwrap_or_default();
            record.layout_key = Some(cd_key(&report.toc));
            record.files = report
                .outputs
                .iter()
                .map(|f| Output {
                    path: f.path.clone(),
                    size_bytes: Some(f.size_bytes),
                    ..Default::default()
                })
                .collect();
        }
    });
}

pub(crate) fn cd_key(toc: &crate::commands::CdTocDto) -> String {
    format!(
        "cd:{}",
        crate::cd::log::sha256_hex(&serde_json::to_vec(toc).unwrap_or_default())
    )
}

fn relocate(record: &mut Capture, result: &HeadlessRunResultDto, staging: Option<&Path>) {
    record.drive = Some(result.drive.clone());
    record.finished_at.clone_from(&result.finished_at);
    record.origin.clone_from(&result.origin);
    record.outcome.clone_from(&result.outcome);
    let old = record.destination.clone();
    record.destination.clone_from(&result.destination);
    let Some(destination) = &result.destination else {
        record.files.clear();
        return;
    };
    let from = if result.mode == "cd" {
        old.as_deref().map(Path::new).or(staging)
    } else {
        staging
    };
    if let Some(from) = from {
        record.files.retain_mut(|f| {
            let Ok(rel) = Path::new(&f.path).strip_prefix(from) else {
                return false;
            };
            if !rel
                .components()
                .all(|p| matches!(p, std::path::Component::Normal(_)))
            {
                return false;
            }
            f.path = Path::new(destination).join(rel).display().to_string();
            // A cross-filesystem publication copies bytes to a new inode. Use the
            // final file's modification time, even when the original was staged.
            f.modified_ms = None;
            f.modified_ms = f.metadata_on_disk().as_ref().and_then(modified_ms);
            true
        });
    }
}

pub(crate) fn record_finalized_capture(
    result: &HeadlessRunResultDto,
    layout_key: Option<&str>,
    title_ids: &[u32],
    staging: Option<&Path>,
) {
    let mut state = jobs();
    state.staging.retain(|s| Some(s.as_path()) != staging);
    let Some(job_id) = result.job_id.as_ref() else {
        return;
    };
    let Some(mut pending) = state.pending.remove(job_id) else {
        return;
    };
    drop(state);
    let record = &mut pending.record;
    if let Some(key) = layout_key {
        if record
            .layout_key
            .as_deref()
            .is_some_and(|known| known != key)
        {
            record.edition = None;
            record.name.clear();
            for f in &mut record.files {
                f.metadata = None;
            }
        }
        record.layout_key = Some(key.into());
    }
    if !title_ids.is_empty() {
        record.title_ids = title_ids.to_vec();
    }
    relocate(record, result, staging);
    save(record);
}

fn same_capture(record: &Capture, key: &str, mode: &str, ids: &[u32]) -> bool {
    if !key.starts_with("v1:")
        || record.layout_key.as_deref() != Some(key)
        || record.outcome != "success"
        || record.mode != mode
        || record.files.is_empty()
        || ids.is_empty()
        || ids.len() != record.files.len()
    {
        return false;
    }
    let mut found = record.title_ids.clone();
    let mut desired = ids.to_vec();
    found.sort_unstable();
    desired.sort_unstable();
    found == desired && found.windows(2).all(|pair| pair[0] != pair[1]) && outputs_present(record)
}

fn modified_ms(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

impl Output {
    fn unchanged(&self) -> bool {
        self.modified_ms.is_some() && self.metadata_on_disk().is_some()
    }

    fn metadata_on_disk(&self) -> Option<std::fs::Metadata> {
        let path = Path::new(&self.path);
        if !path.is_absolute() || !crate::platforms::local_path_syntax(path) {
            return None;
        }
        let metadata = path.symlink_metadata().ok()?;
        if !metadata.is_file() || metadata.len() == 0 || Some(metadata.len()) != self.size_bytes {
            return None;
        }
        if self.modified_ms.is_some() && modified_ms(&metadata) != self.modified_ms {
            return None;
        }
        Some(metadata)
    }
}

/// Only follow *our own* successful in-place edits. A replaced or previously
/// changed MKV must never inherit an episode binding based on its filename.
pub(crate) fn track_chapter_edit<T>(
    raw: &str,
    apply: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let path = Path::new(raw.trim());
    let before = (path.is_absolute()
        && crate::platforms::local_path_syntax(path)
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv")))
    .then(|| path.symlink_metadata().ok())
    .flatten()
    .filter(|metadata| metadata.is_file() && metadata.len() > 0);
    let result = apply()?;
    if let Some(before) = before
        && let Err(error) = refresh_edited_mkv(&store::root(), path, &before)
    {
        // A history failure does not undo a successful mkvpropedit invocation.
        crate::logging::record_warn("history", format!("[CAPTURE_HISTORY_UPDATE] {error}"));
    }
    Ok(result)
}

fn refresh_edited_mkv(root: &Path, path: &Path, before: &std::fs::Metadata) -> std::io::Result<()> {
    let after = path.symlink_metadata()?;
    if !before.is_file() || !after.is_file() || after.len() == 0 {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
            return Ok(());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if before.creation_time() != after.creation_time() {
            return Ok(());
        }
    }
    let (Some(old_time), Some(new_time)) = (modified_ms(before), modified_ms(&after)) else {
        return Ok(());
    };
    if (old_time, before.len()) == (new_time, after.len()) {
        return Ok(());
    }
    let matches = |file: &Output| {
        Path::new(&file.path) == path
            && file.size_bytes == Some(before.len())
            && file.modified_ms == Some(old_time)
    };
    let eligible = |record: &Capture| {
        record.mode == "mkv"
            && matches!(record.outcome.as_str(), "success" | "partial")
            && record.files.iter().filter(|file| matches(file)).count() == 1
    };
    for record in store::list(root)?.iter().filter(|record| eligible(record)) {
        store::update(root, &record.job_id, |latest| {
            if !eligible(latest) {
                return false;
            }
            let Some(file) = latest.files.iter_mut().find(|file| matches(file)) else {
                return false;
            };
            file.size_bytes = Some(after.len());
            file.modified_ms = Some(new_time);
            file.unchanged()
        })?;
    }
    Ok(())
}

fn outputs_present(record: &Capture) -> bool {
    let mut seen = std::collections::HashSet::new();
    !record.files.is_empty()
        && record.files.iter().all(|output| {
            #[cfg(windows)]
            let key = output.path.replace('/', "\\").to_lowercase();
            #[cfg(not(windows))]
            let key = &output.path;
            seen.insert(key) && output.unchanged()
        })
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum CaptureQuery {
    Job {
        job_id: String,
    },
    Mkv {
        layout_key: String,
        title_ids: Vec<u32>,
    },
    Cd {
        toc: crate::commands::CdTocDto,
    },
}

#[derive(Serialize)]
pub struct CheckedCapture {
    pub record: Capture,
    pub available: Vec<bool>,
}

impl CheckedCapture {
    /// Shared, receipt-bound input for chapter review and episode matching.
    /// Never attach metadata to a file using list order or its basename.
    pub(crate) fn verified_mkv(
        &self,
        index: usize,
    ) -> Result<(&Output, Option<&DiscGuideMatch>), &'static str> {
        let row = &self.record;
        let file = row.files.get(index).ok_or("changed")?;
        if row.mode != "mkv"
            || !matches!(row.outcome.as_str(), "success" | "partial")
            || self.available.get(index) != Some(&true)
            || !Path::new(&file.path)
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("mkv"))
        {
            return Err("changed");
        }
        if row
            .files
            .iter()
            .filter(|other| {
                #[cfg(windows)]
                {
                    file.path.eq_ignore_ascii_case(&other.path)
                }
                #[cfg(not(windows))]
                {
                    file.path == other.path
                }
            })
            .count()
            != 1
        {
            return Err("duplicateFile");
        }
        let guide = file.metadata.as_ref().filter(|m| {
            file.title_id == Some(m.title_id)
                && row.title_ids.iter().filter(|&&id| id == m.title_id).count() == 1
                && row
                    .files
                    .iter()
                    .filter(|f| f.title_id == file.title_id)
                    .count()
                    == 1
        });
        Ok((file, guide))
    }
}

/// A host check only accepts opaque job IDs or disc data. Never use a client
/// supplied path here. Ordinary listing doesn't stat any output folders.
pub fn check(query: CaptureQuery) -> Result<Option<CheckedCapture>, String> {
    check_in(&store::root(), query).map_err(|error| format!("[CAPTURE_HISTORY_CHECK] {error}"))
}

fn check_in(root: &Path, query: CaptureQuery) -> std::io::Result<Option<CheckedCapture>> {
    let record = match query {
        CaptureQuery::Job { job_id } => {
            if !store::directory(root)? {
                return Ok(None);
            }
            match store::read(root, &job_id) {
                Ok(r) => Some(r),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            }
        }
        CaptureQuery::Mkv {
            layout_key,
            title_ids,
        } => {
            if !layout_key.starts_with("v1:")
                || layout_key.len() != 67
                || title_ids.is_empty()
                || title_ids.len() > 4096
            {
                return Ok(None);
            }
            store::list(root)?
                .into_iter()
                .find(|row| same_capture(row, &layout_key, "mkv", &title_ids))
        }
        CaptureQuery::Cd { toc } => {
            if toc.tracks.is_empty() || toc.tracks.len() > 99 {
                return Ok(None);
            }
            let key = cd_key(&toc);
            store::list(root)?.into_iter().find(|row| {
                row.mode == "cd"
                    && row.outcome == "success"
                    && row.layout_key.as_deref() == Some(&key)
                    && outputs_present(row)
            })
        }
    };
    Ok(record.map(|record| CheckedCapture {
        available: record.files.iter().map(Output::unchanged).collect(),
        record,
    }))
}

pub(crate) fn saved_job_id(key: &str, mode: &str, ids: &[u32]) -> Option<String> {
    if ids.is_empty() || !key.starts_with("v1:") {
        return None;
    }
    store::list(&store::root())
        .ok()?
        .into_iter()
        .find(|record| same_capture(record, key, mode, ids))
        .map(|record| record.job_id)
}

pub fn list() -> Result<Vec<Capture>, String> {
    store::list(&store::root()).map_err(|error| format!("[CAPTURE_HISTORY_READ] {error}"))
}
pub fn write_nfos(job_id: &str, entries: Vec<RecordedEpisode>) -> Result<Vec<String>, String> {
    write_nfos_in(&store::root(), job_id, entries)
}

pub(crate) fn preview_nfos(
    job_id: &str,
    entries: Vec<RecordedEpisode>,
) -> Result<Vec<String>, String> {
    episodes::preview_nfos(bound_episodes(&store::root(), job_id, entries)?)
}

pub(crate) fn valid_job_id(id: &str) -> bool {
    store::key(id).is_ok()
}

fn write_nfos_in(
    root: &Path,
    job_id: &str,
    entries: Vec<RecordedEpisode>,
) -> Result<Vec<String>, String> {
    episodes::write_nfos(bound_episodes(root, job_id, entries)?)
}

fn bound_episodes(
    root: &Path,
    job_id: &str,
    entries: Vec<RecordedEpisode>,
) -> Result<Vec<episodes::EpisodeEntry>, String> {
    const CHANGED: &str = "[CAPTURE_HISTORY_CHANGED] 抓取记录或文件已变化，请重新打开记录。";
    if entries.is_empty() || entries.len() > 512 || !store::directory(root).unwrap_or(false) {
        return Err(CHANGED.into());
    }
    let capture = store::read(root, job_id).map_err(|_| CHANGED)?;
    if capture.mode != "mkv" || !matches!(capture.outcome.as_str(), "success" | "partial") {
        return Err(CHANGED.into());
    }
    let folder = Path::new(capture.destination.as_deref().ok_or(CHANGED)?);
    if !folder.is_absolute()
        || folder.parent().is_none()
        || !crate::platforms::local_path_syntax(folder)
        || !folder
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(CHANGED.into());
    }
    let canonical = folder.canonicalize().map_err(|_| CHANGED)?;
    let mut plan = Vec::with_capacity(entries.len());
    for entry in entries {
        let output = capture.files.get(entry.file_index).ok_or(CHANGED)?;
        let path = Path::new(&output.path);
        let relative = path.strip_prefix(folder).map_err(|_| CHANGED)?;
        if !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
            || !path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mkv"))
            || !path
                .canonicalize()
                .is_ok_and(|actual| actual == canonical.join(relative))
            || !output.unchanged()
        {
            return Err(CHANGED.into());
        }
        plan.push(entry.bind(path.to_owned()));
    }
    Ok(plan)
}

pub fn forget(job_id: &str) -> Result<(), String> {
    store::forget(&store::root(), job_id)
        .map_err(|error| format!("[CAPTURE_HISTORY_FORGET] {error}"))
}
