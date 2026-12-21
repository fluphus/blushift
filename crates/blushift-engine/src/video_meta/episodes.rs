//! 写入已核对的分集资料。写入不再联网，预览与落盘使用同一份数据。

use crate::metadata::bangumi::xml_escape;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EpisodeEntry {
    path: PathBuf,
    show_title: String,
    season: u32,
    episode: u32,
    title: String,
    plot: Option<String>,
    aired: Option<String>,
    runtime_minutes: Option<u32>,
}

/// Only the receipt identifies a file on the host. A remote caller cannot
/// supply a path, even as a fallback for an index that no longer exists.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedEpisode {
    pub(crate) file_index: usize,
    show_title: String,
    season: u32,
    episode: u32,
    title: String,
    plot: Option<String>,
    aired: Option<String>,
    runtime_minutes: Option<u32>,
}

impl RecordedEpisode {
    pub(crate) fn bind(self, path: PathBuf) -> EpisodeEntry {
        EpisodeEntry {
            path,
            show_title: self.show_title,
            season: self.season,
            episode: self.episode,
            title: self.title,
            plot: self.plot,
            aired: self.aired,
            runtime_minutes: self.runtime_minutes,
        }
    }
}

fn nfo_xml(entry: &EpisodeEntry) -> Result<String, String> {
    if entry.show_title.trim().is_empty()
        || entry.title.trim().is_empty()
        || entry.title.len() > 4096
        || entry.show_title.len() > 4096
        || entry.plot.as_ref().is_some_and(|s| s.len() > 65536)
        || entry.aired.as_ref().is_some_and(|s| s.len() > 32)
        || [
            Some(entry.show_title.as_str()),
            Some(entry.title.as_str()),
            entry.plot.as_deref(),
            entry.aired.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|text| {
            text.chars().any(|c| {
                (c < ' ' && !matches!(c, '\t' | '\n' | '\r'))
                    || matches!(c, '\u{fffe}' | '\u{ffff}')
            })
        })
        || entry.episode == 0
        || entry.episode > 99999
        || entry.season > 9999
    {
        return Err("[EPISODE_INVALID] 请检查剧名、集名和季集编号。".into());
    }
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<episodedetails>\n");
    let mut field = |tag: &str, text: &str| {
        if !text.trim().is_empty() {
            xml.push_str(&format!("  <{tag}>{}</{tag}>\n", xml_escape(text.trim())));
        }
    };
    field("title", &entry.title);
    field("showtitle", &entry.show_title);
    field("season", &entry.season.to_string());
    field("episode", &entry.episode.to_string());
    if let Some(value) = &entry.plot {
        field("plot", value);
    }
    if let Some(value) = &entry.aired {
        field("aired", value);
    }
    if let Some(minutes) = entry.runtime_minutes.filter(|n| *n > 0) {
        field("runtime", &minutes.to_string());
    }
    xml.push_str("</episodedetails>\n");
    Ok(xml)
}

fn nfo_path(path: &Path) -> Result<PathBuf, String> {
    let invalid = || {
        format!(
            "[EPISODE_PATH] 找不到有效的本地 MKV 文件 {}",
            path.display()
        )
    };
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
        || !path
            .file_stem()
            .is_some_and(|stem| !stem.to_string_lossy().trim().is_empty())
        || !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        return Err(invalid());
    }
    // 规范化父目录以识别同一输出的路径别名，扩展名由后端固定。
    let folder = fs::canonicalize(path.parent().ok_or_else(invalid)?).map_err(|_| invalid())?;
    let name = path.file_name().ok_or_else(invalid)?;
    #[cfg(windows)]
    if name.to_string_lossy().contains(':') {
        return Err(invalid());
    }
    Ok(folder.join(name).with_extension("nfo"))
}

/// 先完整校验批次，再逐文件独占新建。遇到同名文件或并发写入时保留已有内容。
pub fn write_nfos(entries: Vec<EpisodeEntry>) -> Result<Vec<String>, String> {
    let plan = validated_plan(&entries)?;
    let mut written = Vec::new();
    for ((path, xml), entry) in plan.into_iter().zip(entries) {
        let display = entry.path.with_extension("nfo").display().to_string();
        let failure = |err| {
            format!(
                "[EPISODE_WRITE] 已写入 {} 集，写入 {display} 失败。{err}",
                written.len()
            )
        };
        let mut file = File::create_new(&path).map_err(failure)?;
        if let Err(err) = file.write_all(xml.as_bytes()).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(failure(err));
        }
        written.push(display);
    }
    Ok(written)
}

pub(crate) fn preview_nfos(entries: Vec<EpisodeEntry>) -> Result<Vec<String>, String> {
    validated_plan(&entries)?;
    Ok(entries
        .iter()
        .map(|e| e.path.with_extension("nfo").display().to_string())
        .collect())
}

fn validated_plan(entries: &[EpisodeEntry]) -> Result<Vec<(PathBuf, String)>, String> {
    if entries.is_empty() || entries.len() > 512 {
        return Err("[EPISODE_INVALID] 每批可写入 1 到 512 集。".into());
    }
    let mut paths = HashSet::new();
    let mut numbers = HashSet::new();
    let mut plan = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = nfo_path(&entry.path)?;
        let key = path.to_string_lossy();
        #[cfg(windows)]
        let key = key.to_lowercase();
        if !paths.insert(key.to_string()) || !numbers.insert((entry.season, entry.episode)) {
            return Err("[EPISODE_CONFLICT] 同一个文件或集号出现多次，请重新匹配。".into());
        }
        if fs::symlink_metadata(&path).is_ok() {
            return Err(format!(
                "[EPISODE_EXISTS] {} 已存在。请跳过此文件或先移走原 NFO。",
                entry.path.with_extension("nfo").display()
            ));
        }
        plan.push((path, nfo_xml(entry)?));
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;

    fn entry(path: &Path, number: u32) -> EpisodeEntry {
        serde_json::from_value(serde_json::json!({
            "path": path, "showTitle": "A & B", "title": format!("第 <{number}> 集"),
            "episode": number, "season": 2, "plot": "序章", "aired": "2026-01-01",
            "runtimeMinutes": 24,
        }))
        .unwrap()
    }

    #[test]
    fn two_episodes_are_bound_to_files_and_do_not_touch_video() {
        let dir = TempDir::new("episodes");
        let a = dir.write("t03.mkv", b"video A");
        let b = dir.write("t01.MKV", b"video B");
        let paths = write_nfos(vec![entry(&a, 5), entry(&b, 6)]).unwrap();
        assert_eq!(paths.len(), 2);
        for (path, number) in [(&a, 5), (&b, 6)] {
            let xml = fs::read_to_string(path.with_extension("nfo")).unwrap();
            assert!(xml.contains("<episodedetails>"));
            assert!(xml.contains("<showtitle>A &amp; B</showtitle>"));
            assert!(xml.contains("<season>2</season>"));
            assert!(xml.contains(&format!("<episode>{number}</episode>")));
            assert!(xml.contains(&format!("<title>第 &lt;{number}&gt; 集</title>")));
            assert!(xml.contains("<runtime>24</runtime>"));
        }
        assert_eq!(fs::read(a).unwrap(), b"video A");
        assert_eq!(fs::read(b).unwrap(), b"video B");
    }

    #[test]
    fn conflicts_are_checked_before_writing_the_first_file() {
        let dir = TempDir::new("nfo-conflict");
        let a = dir.write("a.mkv", b"A");
        let b = dir.write("b.mkv", b"B");
        let txt = dir.write("readme.txt", b"text");
        for invalid in [
            entry(&a, 2),
            entry(&b, 1),
            entry(&b, 0),
            entry(&txt, 3),
            entry(Path::new("../a.mkv"), 2),
        ] {
            assert!(write_nfos(vec![entry(&a, 1), invalid]).is_err());
        }
        let existing = dir.write("b.nfo", b"keep");
        assert!(
            write_nfos(vec![entry(&a, 1), entry(&b, 2)])
                .unwrap_err()
                .contains("EPISODE_EXISTS")
        );
        assert!(!a.with_extension("nfo").exists());
        assert_eq!(fs::read(existing).unwrap(), b"keep");
    }
}
