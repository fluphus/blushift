//! Convert either CLI input form to the same request before validation and execution.

use super::{chapter_apply, read_json_input, split, CliOutcome, ParsedOptions, EXIT_USAGE};
use split::{MkvSplitRequestDto, SplitRangeInputDto, SplitSegmentInputDto};

fn invalid(message: impl std::fmt::Display) -> CliOutcome {
    CliOutcome::fail(EXIT_USAGE, format!("[MKV_SPLIT_INPUT_INVALID] {message}"))
}

pub(super) fn request(
    parsed: &ParsedOptions,
    stdin: Option<&str>,
    usage: &str,
) -> Result<MkvSplitRequestDto, CliOutcome> {
    let enable = parsed.flag("truehd-preroll");
    let disable = parsed.flag("no-truehd-preroll");
    if enable && disable {
        return Err(invalid(
            "--truehd-preroll 和 --no-truehd-preroll 不能同时使用。",
        ));
    }
    let manual = ["mkv", "output-dir", "cut"]
        .iter()
        .any(|name| parsed.value(name).is_some());
    let mut request: MkvSplitRequestDto = if let Some(path) = parsed.value("plan") {
        if manual {
            return Err(invalid(format!(
                "--plan 不能与 --mkv、--output-dir 或 --cut 混用。\n{usage}"
            )));
        }
        let text = read_json_input(path, stdin, "分割计划", "MKV_SPLIT_INPUT_INVALID")
            .map_err(|error| CliOutcome::fail(EXIT_USAGE, error))?;
        serde_json::from_str(&text)
            .map_err(|error| invalid(format!("分割计划 JSON 解析失败：{error}")))?
    } else {
        if !manual {
            return Err(invalid(format!(
                "请提供 --plan 或使用 --mkv、--output-dir 和 --cut。\n{usage}"
            )));
        }
        let source = parsed.require("mkv", usage)?;
        let output = parsed.require("output-dir", usage)?;
        MkvSplitRequestDto {
            source_mkv: absolute_path(source, "--mkv")?,
            output_dir: absolute_path(output, "--output-dir")?,
            segments: manual_segments(parsed.values("cut"))?,
            total_duration_ns: None,
            overwrite: false,
            true_hd_preroll: split::default_true_hd_preroll(),
        }
    };
    // Explicit CLI choices override JSON. Otherwise keep the plan's choice.
    if enable || disable {
        request.true_hd_preroll = enable;
    }
    Ok(request)
}

// Only the convenience form accepts relative paths. The JSON plan keeps its
// absolute-path contract, and the output directory need not exist for a preview.
fn absolute_path(raw: &str, flag: &str) -> Result<String, CliOutcome> {
    let raw = raw.trim();
    if raw.starts_with('-') {
        return Err(invalid(format!("{flag} 路径不能以 '-' 开头。")));
    }
    std::path::absolute(raw)
        .map_err(|error| invalid(format!("{flag} 路径无效：{error}")))?
        .into_os_string()
        .into_string()
        .map_err(|_| invalid(format!("{flag} 路径包含无效的 Unicode 字符。")))
}

fn manual_segments(cuts: &[String]) -> Result<Vec<SplitSegmentInputDto>, CliOutcome> {
    if cuts.is_empty() || cuts.len() >= split::MAX_SPLIT_SEGMENTS {
        return Err(invalid(format!(
            "手动分割需要 1 至 {} 个 --cut 切点。",
            split::MAX_SPLIT_SEGMENTS - 1
        )));
    }
    let segment = |number: usize, start_ns, end_ns| SplitSegmentInputDto {
        file_name: format!("part-{number:03}.mkv"),
        ranges: vec![SplitRangeInputDto { start_ns, end_ns }],
    };
    let mut segments = Vec::with_capacity(cuts.len() + 1);
    let mut start_ns = 0;
    for (index, cut) in cuts.iter().enumerate() {
        let number = index + 1;
        let end_ns = parse_cut_ns(cut).ok_or_else(|| {
            invalid(format!(
                "第 {number} 个 --cut 无效或溢出。请使用 HH:MM:SS 或秒数，小数部分最多 9 位。"
            ))
        })?;
        if end_ns <= start_ns || end_ns > chapter_apply::MAX_CHAPTER_START_NS {
            return Err(invalid(format!(
                "第 {number} 个 --cut 超出范围。切点须大于 0、严格递增且不超过 {}。",
                chapter_apply::format_chapter_time_ns(chapter_apply::MAX_CHAPTER_START_NS)
            )));
        }
        segments.push(segment(number, start_ns, Some(end_ns)));
        start_ns = end_ns;
    }
    // Keep the last range open. The shared validator rejects starts at or
    // beyond a known EOF, even within its tolerance for an explicit final end.
    segments.push(segment(cuts.len() + 1, start_ns, None));
    Ok(segments)
}

/// Parse ASCII decimal seconds or HH:MM:SS with an optional nanosecond fraction.
/// Integer arithmetic preserves every digit, including the last one before EOF.
fn parse_cut_ns(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    fn digits(field: &str) -> Option<u64> {
        if !field.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        field.parse().ok()
    }

    let (whole, nanos) = match raw.split_once('.') {
        Some((whole, fraction)) if (1..=9).contains(&fraction.len()) => (
            whole,
            digits(fraction)? * 10u64.pow(9 - fraction.len() as u32),
        ),
        Some(_) => return None,
        None => (raw, 0),
    };
    let seconds = if let Some((hours, clock)) = whole.split_once(':') {
        let (minutes, seconds) = clock.split_once(':')?;
        // Also accept the unpadded hours shown on the desktop timeline.
        if minutes.len() != 2 || seconds.len() != 2 {
            return None;
        }
        let minutes = digits(minutes)?;
        let seconds = digits(seconds)?;
        if minutes >= 60 || seconds >= 60 {
            return None;
        }
        digits(hours)?
            .checked_mul(3600)?
            .checked_add(minutes * 60 + seconds)?
    } else {
        digits(whole)?
    };
    seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_convenience_form_resolves_relative_paths() {
        let mut direct = ParsedOptions::default();
        for (name, value) in [("mkv", "movie.mkv"), ("output-dir", "parts"), ("cut", "10")] {
            direct.values.insert(name.into(), vec![value.into()]);
        }
        let built = request(&direct, None, "").unwrap();
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            std::path::Path::new(&built.source_mkv),
            cwd.join("movie.mkv")
        );
        assert_eq!(std::path::Path::new(&built.output_dir), cwd.join("parts"));
        assert!(!built.overwrite && built.true_hd_preroll);

        let mut plan = ParsedOptions::default();
        plan.values.insert("plan".into(), vec!["-".into()]);
        let body = r#"{"sourceMkv":"movie.mkv","outputDir":"parts","segments":[]}"#;
        let loaded = request(&plan, Some(body), "").unwrap();
        assert_eq!(loaded.source_mkv, "movie.mkv");
        assert_eq!(loaded.output_dir, "parts");
        assert!(loaded.true_hd_preroll);
    }

    #[test]
    fn cut_times_are_exact_to_one_nanosecond() {
        for (time, expected) in [
            ("0.000000001", 1),
            ("00:00:00.1", 100_000_000),
            ("01:02:03.000000009", 3_723_000_000_009),
            (" 1:02:03.000000009 ", 3_723_000_000_009),
            ("3723.000000009", 3_723_000_000_009),
            (
                "99:59:59.999999999",
                chapter_apply::MAX_CHAPTER_START_NS - 1,
            ),
            ("100:00:00", chapter_apply::MAX_CHAPTER_START_NS),
            ("18446744073.709551615", u64::MAX),
        ] {
            assert_eq!(parse_cut_ns(time), Some(expected), "{time}");
        }
    }

    #[test]
    fn cut_times_reject_malformed_oversized_and_unordered_values() {
        for invalid in [
            "",
            " ",
            "1.",
            ".5",
            "1..2",
            "+2",
            "-1",
            "1e3",
            "NaN",
            "Infinity",
            "1,5",
            "１",
            "1.1234567890",
            "00:00:01.0000000000",
            "1:02",
            ":02:03",
            "01:2:03",
            "01:02:3",
            "00:60:00",
            "00:00:60",
            "00:01:02:03",
            "00:-1:02",
            "00:00:0x",
            "18446744073.709551616",
            "18446744074",
            "18446744073709551616",
            "18446744073709551615:00:00",
        ] {
            assert_eq!(parse_cut_ns(invalid), None, "{invalid:?}");
        }
        for invalid in [
            vec![],
            vec!["0"],
            vec!["00:00:00.0"],
            vec!["360000.000000001"],
            vec!["1", "00:00:01.0"],
            vec!["2", "1.999999999"],
        ] {
            let cuts = invalid.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(manual_segments(&cuts).is_err(), "{cuts:?}");
        }
    }

    #[test]
    fn cut_limit_reserves_a_segment_for_the_tail() {
        let cuts = (1..=split::MAX_SPLIT_SEGMENTS)
            .map(|n| n.to_string())
            .collect::<Vec<_>>();
        assert!(manual_segments(&cuts).is_err());
        let segments = manual_segments(&cuts[..cuts.len() - 1]).expect("maximum cuts");
        assert_eq!(segments.len(), split::MAX_SPLIT_SEGMENTS);
        assert_eq!(segments.last().expect("tail").ranges[0].end_ns, None);
    }
}
