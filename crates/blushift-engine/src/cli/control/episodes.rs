//! Episode lookup mirrors the desktop's provider operations. Matching is
//! deliberately offline and never sends paths, drive information or receipts.
use super::{Command, Failure, Options, Response, history, invalid};
use crate::capture_history::{self, CaptureQuery, CheckedCapture};
use crate::cli::{EXIT_OPERATION_FAILED, EXIT_SOURCE};
use crate::video_meta::tmdb;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Episode {
    episode_number: u32,
    title: String,
    #[serde(default)]
    title_cn: Option<String>,
    #[serde(default)]
    aired: Option<String>,
    #[serde(default)]
    runtime_minutes: Option<u32>,
    #[serde(default)]
    plot: Option<String>,
}

#[derive(Deserialize)]
struct Catalog {
    season: Option<u32>,
    episodes: Vec<Episode>,
}

pub(super) fn catalog_schema() -> Value {
    json!({"type":"object","required":["episodes"],
        "properties":{"season":{"type":["integer","null"],"minimum":0,"maximum":9999},
            "episodes":{"type":"array","items":{"type":"object","required":["episodeNumber","title"],
                 "properties":{"episodeNumber":{"type":"integer","minimum":1,"maximum":99999},
                    "title":{"type":"string"},"titleCn":{"type":["string","null"]},
                    "aired":{"type":["string","null"]},"runtimeMinutes":{"type":["integer","null"]},
                    "plot":{"type":["string","null"]}}}}}})
}

fn number(raw: &str, min: u32, max: u32) -> Result<u32, Failure> {
    raw.parse::<u32>()
        .ok()
        .filter(|n| raw.bytes().all(|b| b.is_ascii_digit()) && (min..=max).contains(n))
        .ok_or_else(|| invalid(format!("编号需是 {min} 到 {max} 之间的整数")))
}

pub(super) fn assignment(value: &str) -> Result<(usize, Option<u32>), String> {
    let error = "--assign 需要 文件序号=集号 或 文件序号=skip";
    let (index, episode) = value.split_once('=').ok_or(error)?;
    let index = number(index, 0, u32::MAX).map_err(|_| error)? as usize;
    let ep = if episode == "skip" {
        None
    } else {
        Some(number(episode, 1, 99999).map_err(|_| error)?)
    };
    Ok((index, ep))
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn provider_error(e: String) -> Failure {
    let code = match crate::cli::error_code_from_message(&e).as_str() {
        "TMDB_API_KEY_MISSING" => {
            return Failure(
                EXIT_SOURCE,
                "[TMDB_API_KEY_MISSING] 请先配置 TMDB，或用 --api-key-env 指定环境变量名。".into(),
            );
        }
        "TMDB_INVALID_API_KEY" | "TMDB_AUTH_FAILED" => "TMDB_AUTH_FAILED",
        "TMDB_INVALID_LANGUAGE" => "TMDB_INVALID_LANGUAGE",
        "TMDB_NOT_IN_DATABASE" => "TMDB_NOT_IN_DATABASE",
        "TMDB_RATE_LIMITED" => "TMDB_RATE_LIMITED",
        "BGM_RATE_LIMITED" => "BGM_RATE_LIMITED",
        _ => "EPISODE_LOOKUP_FAILED",
    };
    Failure(
        EXIT_OPERATION_FAILED,
        format!("[{code}] 未能获取分集资料，请核对来源、作品编号和网络。"),
    )
}

fn lookup(action: Command, opts: &Options) -> Response {
    let v = &opts.values;
    let provider = v.get("--provider").copied().unwrap_or("tmdb");
    let specials = v.contains_key("--specials");
    let language = v.get("--language").copied();
    let id = v.get("--id").map(|s| number(s, 1, u32::MAX)).transpose()?;
    let season = v
        .get("--season")
        .map(|s| number(s, 0, tmdb::TMDB_TV_SEASON_MAX))
        .transpose()?;
    let year = v.get("--year").map(|s| number(s, 1000, 9999)).transpose()?;
    let filter = v.get("--type").copied();
    match provider {
        "bangumi" => {
            if language.is_some()
                || year.is_some()
                || season.is_some()
                || v.contains_key("--api-key-env")
                || filter.is_some_and(|s| !matches!(s, "anime" | "movie"))
            {
                return Err(invalid(
                    "Bangumi 搜索支持 --type anime|movie，集表可用 --specials。",
                ));
            }
        }
        "tmdb" => {
            if filter.is_some() || specials || action == Command::List && season.is_none() {
                return Err(invalid(
                    "TMDB 使用 --season 指定季号，特别篇为 0。--type 和 --specials 仅限 Bangumi。",
                ));
            }
        }
        _ => return Err(invalid("--provider 只接受 bangumi 或 tmdb")),
    }
    let explicit = v
        .get("--api-key-env")
        .map(|name| {
            if name.len() > 128 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(invalid("--api-key-env 需要环境变量名称，不能传入密钥"));
            }
            std::env::var(name)
                .ok()
                .filter(|key| !key.trim().is_empty())
                .ok_or_else(|| invalid("指定的 TMDB 环境变量不存在或为空"))
        })
        .transpose()?;
    let key = explicit.as_deref();
    let mut text = String::new();
    let data = match action {
        Command::Search => {
            let query = v["--keyword"].trim();
            let (items, cached, credit, warnings): (Vec<Value>, _, _, _) = if provider == "tmdb" {
                let d =
                    tmdb::tv_search_blocking(query, year, language, key).map_err(provider_error)?;
                let results = d
                    .items
                    .into_iter()
                    .map(|s| {
                        json!({
                            "id":s.id, "name":s.name, "originalName":s.original_name, "year":s.year,
                        })
                    })
                    .collect();
                (
                    results,
                    d.from_cache,
                    d.attribution.to_string(),
                    d.warnings.len(),
                )
            } else {
                let d = crate::commands::bgm_search(query.into(), filter.map(String::from))
                    .map_err(provider_error)?;
                let results = d.items.into_iter().filter(|s|matches!(s.subject_type, 2 | 6)).map(|s| json!({
                    "id":s.id, "name":s.display_name, "originalName":s.name, "year":s.year, "subjectType":s.subject_type,
                })).collect();
                (
                    results,
                    d.from_cache,
                    d.attribution.to_string(),
                    d.warnings.len(),
                )
            };
            for item in &items {
                let _ = writeln!(
                    text,
                    "{}  {}  {}",
                    item["id"],
                    clean(item["name"].as_str().unwrap_or_default()),
                    item["year"]
                        .as_u64()
                        .map(|y| y.to_string())
                        .unwrap_or_default()
                );
            }
            json!({"provider":provider,"items":items,"warningCount":warnings,"fromCache":cached,"attribution":credit})
        }
        Command::Seasons => {
            let d =
                tmdb::tv_details_blocking(id.unwrap(), language, key).map_err(provider_error)?;
            if Some(d.id) != id {
                return Err(provider_error(String::new()));
            }
            let _ = writeln!(text, "{}", clean(&d.name));
            for s in &d.seasons {
                let _ = writeln!(
                    text,
                    "{}  {}  {} 集",
                    s.season_number,
                    clean(&s.name),
                    s.episode_count
                );
            }
            json!({"provider":provider,"id":d.id,"name":d.name,"seasons":d.seasons,"warningCount":d.warnings.len(),"fromCache":d.from_cache,"attribution":d.attribution})
        }
        Command::List => {
            let id = id.unwrap();
            let (episodes, cached, credit, warnings, total): (Vec<Episode>, _, _, _, _) =
                if provider == "tmdb" {
                    let d = tmdb::tv_season_blocking(id, season.unwrap(), language, key)
                        .map_err(provider_error)?;
                    if d.tv_id != id || Some(d.season_number) != season {
                        return Err(provider_error(String::new()));
                    }
                    let rows = d
                        .episodes
                        .into_iter()
                        .filter(|t| Some(t.season_number) == season && t.episode_number > 0)
                        .map(|t| Episode {
                            episode_number: t.episode_number,
                            title: t.name,
                            title_cn: None,
                            aired: t.air_date,
                            runtime_minutes: t.runtime_minutes,
                            plot: t.overview,
                        })
                        .collect();
                    (rows, d.from_cache, d.attribution, d.warnings.len(), None)
                } else {
                    let d = crate::commands::bgm_episodes(id, specials).map_err(provider_error)?;
                    if d.subject_id != id {
                        return Err(provider_error(String::new()));
                    }
                    let rows = d
                        .episodes
                        .into_iter()
                        .filter(|t| t.episode_type == u8::from(specials) && t.number > 0)
                        .map(|t| Episode {
                            episode_number: t.number,
                            title: t.title,
                            title_cn: t.title_cn,
                            aired: None,
                            plot: None,
                            runtime_minutes: t
                                .duration_seconds
                                .filter(|n| *n > 0)
                                .map(|s| (s.saturating_add(30) / 60).max(1)),
                        })
                        .collect();
                    (
                        rows,
                        d.from_cache,
                        d.attribution,
                        d.warnings.len(),
                        Some(d.total),
                    )
                };
            for ep in &episodes {
                let _ = writeln!(text, "{}  {}", ep.episode_number, clean(ep.name()));
            }
            json!({"provider":provider,"id":id,"season":season,"specials":specials||season==Some(0),
                "total":total,"warningCount":warnings,"episodes":episodes,"fromCache":cached,"attribution":credit})
        }
        _ => unreachable!(),
    };
    if data["warningCount"].as_u64().unwrap_or(0) > 0 {
        text.push_str("来源返回了提示，资料可能不完整或来自缓存。请复核结果。\n");
    }
    let _ = writeln!(text, "{}", data["attribution"].as_str().unwrap_or_default());
    Ok((data, text))
}

impl Episode {
    fn name(&self) -> &str {
        self.title_cn
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.title.trim())
    }
}

pub(super) fn execute(action: Command, opts: &Options, stdin: Option<&str>) -> Response {
    if action != Command::Match {
        return lookup(action, opts);
    }
    let v = &opts.values;
    let job = v["--job"];
    if !capture_history::valid_job_id(job) {
        return Err(invalid("请提供有效的任务编号"));
    }
    let season = number(v["--season"], 0, 9999)?;
    let start = v.get("--start").map(|s| number(s, 1, 99999)).transpose()?;
    let catalog = v
        .get("--catalog")
        .map(|path| history::read::<Catalog>(path, stdin))
        .transpose()?;
    if catalog
        .as_ref()
        .is_some_and(|c| c.season.is_some_and(|s| s != season))
    {
        return Err(invalid("集表季号与 --season 不一致"));
    }
    if catalog.is_none() && opts.assignments.values().any(Option::is_some) {
        return Err(invalid("指定新集号时请用 --catalog 提供对应的集表"));
    }
    let checked = capture_history::check(CaptureQuery::Job {
        job_id: job.to_string(),
    })
    .map_err(|e| Failure(EXIT_SOURCE, e))?
    .ok_or_else(|| Failure(EXIT_SOURCE, "[CAPTURE_HISTORY_NOT_FOUND] 未找到任务".into()))?;
    match_episodes(
        checked,
        v["--show"].trim(),
        season,
        start,
        catalog,
        &opts.assignments,
    )
}

fn match_episodes(
    checked: CheckedCapture,
    show: &str,
    season: u32,
    start: Option<u32>,
    catalog: Option<Catalog>,
    overrides: &BTreeMap<usize, Option<u32>>,
) -> Response {
    let record = &checked.record;
    if overrides.keys().any(|&i| i >= record.files.len()) {
        return Err(invalid("--assign 的文件序号超出任务范围"));
    }
    if record.mode != "mkv" || !matches!(record.outcome.as_str(), "success" | "partial") {
        return Err(invalid("需要已保存的 MKV 或拆集任务"));
    }
    let split = record.origin == "split";
    if split && (catalog.is_none() || start.is_none()) || !split && start.is_some() {
        return Err(invalid(
            "拆集任务请提供 --catalog 和 --start。原盘只按盘表集号匹配。",
        ));
    }
    let mut source = BTreeMap::new();
    if let Some(c) = &catalog {
        for ep in &c.episodes {
            source
                .entry(ep.episode_number)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(ep));
        }
    }
    // Work out the complete mapping first. A conflict invalidates both
    // suggestions and must not silently award the first file a duplicate number.
    let mut assigned = BTreeMap::<u32, usize>::new();
    let mut skipped = vec![];
    let mut entries = vec![];
    let mut problems = vec![];
    let mut text = String::new();
    let mut slots = Vec::new();
    for index in 0..record.files.len() {
        let result = checked.verified_mkv(index).and_then(|(_, guide)| {
            if let Some(assignment) = overrides.get(&index) {
                return Ok(assignment.map(|n| (n, "")));
            }
            if let Some(start) = start {
                return Ok(Some((start.saturating_add(index as u32), "")));
            }
            let m = guide.ok_or("unbound")?;
            if m.end_episode.is_some() {
                return Err("compilation");
            }
            let Some(episode) = m
                .episode
                .filter(|_| m.kind == "Episode" && m.season == Some(season))
            else {
                return Err("outsideSeason");
            };
            Ok(Some((episode, m.name.trim())))
        });
        if let Ok(Some((n, _))) = result {
            *assigned.entry(n).or_default() += 1;
        }
        slots.push(result);
    }
    for (index, slot) in slots.into_iter().enumerate() {
        let mut issue = |reason: &str| {
            problems.push(json!({"fileIndex":index,"reason":reason}));
            let _ = writeln!(text, "{index}  {reason}");
        };
        let (episode, offline) = match slot {
            Ok(Some(binding)) => binding,
            Ok(None) => {
                skipped.push(index);
                let _ = writeln!(text, "{index}  skip");
                continue;
            }
            Err(reason) => {
                issue(reason);
                continue;
            }
        };
        if !(1..=99999).contains(&episode) {
            issue("invalidNumber");
            continue;
        }
        if assigned[&episode] != 1 {
            issue("duplicateAssignment");
            continue;
        }
        let ep = match source.get(&episode) {
            Some(Some(ep)) => Some(*ep),
            Some(None) => {
                issue("duplicateNumber");
                continue;
            }
            None if catalog.is_some() => {
                issue("missingNumber");
                continue;
            }
            None => None,
        };
        let title = ep.map_or(offline, Episode::name);
        if title.is_empty() {
            issue("missingTitle");
            continue;
        }
        let mut row = json!({"fileIndex":index,"showTitle":show,"season":season,"episode":episode,"title":title});
        if let Some(ep) = ep {
            if let Some(plot) = &ep.plot {
                row["plot"] = json!(plot);
            }
            if let Some(aired) = &ep.aired {
                row["aired"] = json!(aired);
            }
            if let Some(n) = ep.runtime_minutes {
                row["runtimeMinutes"] = json!(n);
            }
        }
        let _ = writeln!(text, "{index}  S{season:02}E{episode:02}  {}", clean(title));
        entries.push(row);
    }
    let complete = problems.is_empty() && !entries.is_empty() && entries.len() <= 512;
    text.push_str("仅供核对，尚未写入 NFO。\n");
    Ok((
        json!({"jobId":record.job_id,"entries":entries,"skipped":skipped,"unmatched":problems,"complete":complete,"requiresConfirmation":true}),
        text,
    ))
}
