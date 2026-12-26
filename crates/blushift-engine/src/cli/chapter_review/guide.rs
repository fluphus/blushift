//! Restore a verified recording for review. Never use a catalog timestamp or
//! infer a title from a filename, directory order or episode-like free text.
use super::{EXIT_SOURCE, EXIT_USAGE, Failure, Options};
use crate::capture_history::{self, CaptureQuery};
use crate::disc_guide::DiscGuideMatch;
use blushift_core::chapter::split::{
    MAX_SPLIT_SEGMENTS, MkvSplitRequestDto, SplitRangeInputDto, SplitSegmentInputDto,
    default_true_hd_preroll, validate_and_build_plan,
};
use serde_json::{Value, json};

const END_MARK_NS: u64 = 2_000_000_000;

pub(super) fn invalid(message: &str) -> Failure {
    (EXIT_USAGE, format!("[CLI_INVALID_ARGUMENT] {message}"))
}

pub(super) fn recording(
    job: &str,
    index: usize,
) -> Result<(String, Option<DiscGuideMatch>), Failure> {
    if !capture_history::valid_job_id(job) {
        return Err(invalid("--job 需要有效的抓取编号"));
    }
    let changed = || {
        (
            EXIT_SOURCE,
            "[CAPTURE_HISTORY_CHANGED] 任务或文件已更改，请先用 history check 核对。".to_owned(),
        )
    };
    let checked = capture_history::check(CaptureQuery::Job {
        job_id: job.to_owned(),
    })
    .map_err(|e| (EXIT_SOURCE, e))?
    .ok_or_else(changed)?;
    let (file, guide) = checked.verified_mkv(index).map_err(|_| changed())?;
    Ok((file.path.clone(), guide.cloned()))
}

fn range(item: &DiscGuideMatch) -> Option<(u32, u32, u32)> {
    let (season, first, last) = (item.season?, item.episode?, item.end_episode?);
    (item.kind == "Episode"
        && season <= 9999
        && first >= 1
        && last > first
        && last <= 9999
        && last - first <= 256)
        .then_some((season, first, last))
}

// Mirror effectiveChapterMarks / suggestGuideChapterCuts in app/src/lib/mkvSplit.ts.
// Use integer comparisons at the 15% boundary and keep a nonzero first mark's intro.
fn suggested_cuts(starts: &[u64], total: u64, count: usize) -> Option<Vec<usize>> {
    if count < 2 || starts.len() < count || starts.len() % count != 0 || starts.last()? >= &total {
        return None;
    }
    let stride = starts.len() / count;
    let mut cuts = Vec::with_capacity(count - 1);
    for i in (0..starts.len()).step_by(stride) {
        let start = if i == 0 { 0 } else { starts[i] };
        let end = starts.get(i + stride).copied().unwrap_or(total);
        let duration = end.checked_sub(start)?;
        let scaled = u128::from(duration) * count as u128;
        if duration <= END_MARK_NS
            || scaled.abs_diff(u128::from(total)) * 100 > u128::from(total) * 15
        {
            return None;
        }
        if i > 0 {
            cuts.push(i + 1);
        }
    }
    Some(cuts)
}

fn guide_name(name: &str) -> Option<&str> {
    let name = name.trim();
    let mut words = name.split_whitespace();
    let placeholder = words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("chapter"))
        && words
            .next()
            .is_some_and(|num| num.bytes().all(|b| b.is_ascii_digit()))
        && words.next().is_none();
    (!name.is_empty()
        && !placeholder
        && name.encode_utf16().count() <= 120
        && !name.chars().any(|c| c < ' ' || c == '\x7f'))
    .then_some(name)
}

pub(super) fn fill_names(draft: &mut [Value], embedded: &[String], catalog: &[String]) {
    let length = draft.len();
    for (index, row) in draft.iter_mut().enumerate() {
        let fixed = (embedded.len() == length)
            .then(|| embedded[index].trim())
            .filter(|n| !n.is_empty());
        let guide = (catalog.len() == length)
            .then(|| guide_name(&catalog[index]))
            .flatten();
        if let Some(name) = fixed {
            row["name"] = json!(name);
            row["status"] = json!("candidate");
            row["source"] = json!("embedded");
        } else if row["status"] == "missing"
            && let Some(name) = guide
        {
            row["name"] = json!(name);
            row["status"] = json!("candidate");
            row["source"] = json!("disc_guide");
        } else if row["status"] == "candidate" {
            row["source"] = json!("ocr");
        }
    }
}

pub(super) fn split_suggestions(
    source: &str,
    starts: &[u64],
    total: u64,
    item: Option<&DiscGuideMatch>,
    options: &Options,
    warnings: &mut Vec<String>,
) -> Result<Value, Failure> {
    let aligned =
        item.is_none_or(|m| m.chapter_names.is_empty() || m.chapter_names.len() == starts.len());
    if !aligned {
        warnings.push("盘表章数与文件不符，未使用盘表章名或分集切点。".into());
    }
    let episodes = item.and_then(range);
    let mut effective = starts;
    if starts.len() > 1
        && starts
            .last()
            .is_some_and(|&t| t <= total && total - t <= END_MARK_NS)
    {
        effective = &starts[..starts.len() - 1];
    }
    let suggested = episodes
        .filter(|_| aligned)
        .and_then(|(_, first, last)| suggested_cuts(effective, total, (last - first + 1) as usize));
    let mut result = json!({
        "effectiveChapterCount":effective.len(),
        "episodeRange":episodes.map(|(s,f,l)|json!({"season":s,"episode":f,"endEpisode":l})),
        "suggestedCuts":suggested,"plan":null
    });
    let Some(output) = &options.split_dir else {
        return Ok(result);
    };
    let mut cuts = options.cuts.clone();
    if cuts.is_empty() {
        if let Some(c) = &suggested {
            cuts = c.clone();
        } else {
            warnings.push("无法确定分集边界。请用 --cut 指定下一集的起始章号。".into());
            return Ok(result);
        }
    }
    cuts.sort_unstable();
    if cuts.len() >= MAX_SPLIT_SEGMENTS
        || cuts.windows(2).any(|p| p[0] == p[1])
        || cuts.iter().any(|&c| c < 2 || c > effective.len())
    {
        return Err(invalid(
            "--cut 应为不重复的有效章号，不含首章和末尾结束标记，最多分成 200 段",
        ));
    }
    let times: Vec<_> = std::iter::once(0)
        .chain(cuts.iter().map(|&c| effective[c - 1]))
        .collect();
    let numbered = episodes.filter(|_| suggested.as_ref() == Some(&cuts));
    let segments = times
        .iter()
        .enumerate()
        .map(|(i, &start_ns)| {
            let file_name = match numbered {
                Some((s, f, _)) => format!("S{s:02}E{:02}.mkv", f + i as u32),
                _ => format!("Part-{:02}.mkv", i + 1),
            };
            SplitSegmentInputDto {
                file_name,
                ranges: vec![SplitRangeInputDto {
                    start_ns,
                    end_ns: times.get(i + 1).copied(),
                }],
            }
        })
        .collect();
    let plan = MkvSplitRequestDto {
        source_mkv: source.to_owned(),
        output_dir: output.clone(),
        segments,
        total_duration_ns: Some(total),
        true_hd_preroll: default_true_hd_preroll(),
        overwrite: false,
    };
    validate_and_build_plan(&plan).map_err(|e| (EXIT_USAGE, e))?;
    result["plan"] = json!(plan);
    result["cuts"] = json!(cuts);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_then_ocr_then_aligned_catalog_preserves_conflicts_and_holes() {
        let mut rows = vec![
            json!({"status":"candidate","name":"OCR"}),
            json!({"status":"candidate","name":"OCR"}),
            json!({"status":"missing"}),
            json!({"status":"missing"}),
            json!({"status":"conflict"}),
            json!({"status":"missing"}),
        ];
        let mut embedded = vec![String::new(); 6];
        embedded[0] = "  幕間  ".into();
        fill_names(&mut rows, &embedded, &["misaligned".into()]);
        assert_eq!(rows[0]["name"], "幕間");
        assert_eq!(rows[2]["status"], "missing");
        fill_names(
            &mut rows,
            &embedded,
            &["no", "no", "", "Finale", "no", "Chapter 6"].map(String::from),
        );
        assert_eq!(rows[0]["source"], "embedded");
        assert_eq!(rows[1]["name"], "OCR");
        assert_eq!(rows[2]["status"], "missing");
        assert_eq!(rows[3]["name"], "Finale");
        assert_eq!(rows[3]["source"], "disc_guide");
        assert_eq!(rows[4]["status"], "conflict");
        assert_eq!(rows[5]["status"], "missing");
    }
    #[test]
    fn hints_use_existing_marks_and_the_same_tolerance_as_the_ui() {
        let s = 1_000_000_000;
        assert_eq!(
            suggested_cuts(&[123, 10 * s, 20 * s, 30 * s], 40 * s, 2),
            Some(vec![3])
        );
        assert_eq!(suggested_cuts(&[123, 17 * s], 40 * s, 2), Some(vec![2]));
        assert_eq!(suggested_cuts(&[123, 17 * s - 1], 40 * s, 2), None);
        assert_eq!(suggested_cuts(&[0, s, 3 * s], 5 * s, 2), None);
        assert_eq!(suggested_cuts(&[0, 2 * s], 4 * s, 2), None);
        assert_eq!(
            suggested_cuts(&[0, 10 * s, 20 * s], 30 * s, 3),
            Some(vec![2, 3])
        );
    }
}
