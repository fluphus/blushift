//! 标题探测后的唯一选片入口。显式编号与探测用相同的 --minlength=0。
//! 即使走 MakeMKV all，也保留这次计划的实际编号，供终态历史和重复检查使用。

use std::collections::BTreeMap;
use std::time::Instant;

use crate::makemkv::DiscTitlesDto;

use super::config::{HeadlessSettings, MkvScope};
use super::controller::{select_all_eligible_titles, select_main_feature_title};
use super::policy::{DrivePolicy, PolicyActions};
use super::review::{ReviewReason, stale_review};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Selection {
    pub layout_key: String,
    pub ids: Vec<u32>,
    pub all: bool,
    // 仅人工确认有期限。即使在 FIFO 中等待也不能延长有效期。
    pub expires_at: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Start(Selection),
    Review(ReviewReason),
}

pub(super) fn validate_ids(titles: &DiscTitlesDto, ids: &[u32]) -> Result<(), String> {
    // 人工选择不按全局时长过滤，仍需拦截假轨、无效编号和同号多项。
    validate_selection(titles, ids, 0)
}

fn validate_selection(titles: &DiscTitlesDto, ids: &[u32], minimum: u32) -> Result<(), String> {
    if ids.is_empty() || ids.len() > titles.titles.len() {
        return Err("[HEADLESS_INVALID_TITLE_IDS] 请至少选择一个有效的标题编号".into());
    }
    let mut selected: BTreeMap<_, _> = ids.iter().map(|&id| (id, false)).collect();
    if selected.len() != ids.len() {
        return Err("[HEADLESS_INVALID_TITLE_IDS] 标题编号不能重复".into());
    }
    for title in &titles.titles {
        let Some(found) = selected.get_mut(&title.id) else {
            continue;
        };
        if title.suspected_fake {
            return Err("[HEADLESS_INVALID_TITLE_IDS] 不能选择已标记为疑似假轨的标题".into());
        }
        if *found {
            return Err("[HEADLESS_INVALID_TITLE_IDS] 当前光盘包含重复的标题编号".into());
        }
        if title.duration_seconds.unwrap_or(0) < minimum {
            return Err("[HEADLESS_INVALID_TITLE_IDS] 推荐标题不满足最短时长要求".into());
        }
        *found = true;
    }
    if selected.values().any(|found| !found) {
        return Err("[HEADLESS_INVALID_TITLE_IDS] 所选编号不在当前光盘的标题列表中".into());
    }
    Ok(())
}

/// The CLI and the daemon must accept or reject an entire recommendation together.
pub(crate) fn smart_ids(titles: &DiscTitlesDto, minimum: u32) -> Option<&[u32]> {
    let guide = &titles.guide;
    if guide.needs_review
        || titles.salvaged
        || titles.similar_long_titles.is_some()
        || titles
            .disc
            .titles_count
            .is_some_and(|count| count as usize != titles.titles.len())
        || validate_selection(titles, &guide.recommended_ids, minimum).is_err()
    {
        return None;
    }
    Some(&guide.recommended_ids)
}

pub(super) fn decide(
    settings: &HeadlessSettings,
    policy: DrivePolicy,
    titles: &DiscTitlesDto,
    confirmed: Option<&Selection>,
    saved_job_id: impl FnOnce(&str, &str, &[u32]) -> Option<String>,
) -> Result<Decision, String> {
    let guide = &titles.guide;
    if let Some(choice) = confirmed {
        if choice.all
            || choice.layout_key.is_empty()
            || choice.layout_key != guide.layout_key
            || choice.expires_at.is_none_or(|end| Instant::now() >= end)
        {
            return Err(stale_review());
        }
        // 重新探测后再检查一次。明确人工选择不再询问重复或相似标题。
        validate_ids(titles, &choice.ids)?;
        return Ok(Decision::Start(choice.clone()));
    }
    if policy == DrivePolicy::Review {
        return Ok(Decision::Review(ReviewReason::Manual));
    }
    if titles.similar_long_titles.is_some() {
        return Ok(Decision::Review(ReviewReason::Similar));
    }
    let minimum = settings.min_length_seconds;
    let (ids, all) = match policy.scope(settings) {
        MkvScope::Smart => {
            let Some(ids) = smart_ids(titles, minimum) else {
                return Ok(Decision::Review(ReviewReason::Ambiguous));
            };
            (ids.to_vec(), false)
        }
        MkvScope::Main => {
            let entries: Vec<_> = titles
                .titles
                .iter()
                .map(|t| {
                    (
                        t.id,
                        u64::from(t.duration_seconds.unwrap_or(0)),
                        t.suspected_fake,
                    )
                })
                .collect();
            let id = select_main_feature_title(&entries, minimum).ok_or_else(|| {
                "[HEADLESS_NO_ELIGIBLE_TITLE] 未找到满足最短时长且未被标记为假标题的正片标题"
                    .to_string()
            })?;
            (vec![id], false)
        }
        MkvScope::All => {
            let entries: Vec<_> = titles
                .titles
                .iter()
                .map(|t| (t.id, t.duration_seconds, t.suspected_fake))
                .collect();
            select_all_eligible_titles(&entries, minimum)?
        }
    };
    if !guide.layout_key.is_empty()
        && let Some(job_id) = saved_job_id(&guide.layout_key, "mkv", &ids)
    {
        return Ok(Decision::Review(ReviewReason::Duplicate(job_id)));
    }
    Ok(Decision::Start(Selection {
        layout_key: guide.layout_key.clone(),
        ids,
        all,
        expires_at: None,
    }))
}

#[cfg(test)]
pub(super) fn sample_titles(drive: char) -> DiscTitlesDto {
    use crate::makemkv::{TitlesContext, analyze_info_log, build_titles_dto};
    let (disc, parser) = analyze_info_log(
        r#"TCOUNT:4
CINFO:1,6209,"Blu-ray disc"
TINFO:0,9,0,"1:00:00"
TINFO:1,9,0,"0:00:07"
TINFO:2,9,0,"1:30:00"
TINFO:3,9,0,"2:00:00""#,
    );
    let mut titles = build_titles_dto(
        &disc,
        &parser,
        &TitlesContext {
            drive: Some(drive),
            disc_index: Some(0),
            source: "disc:0".into(),
            cached: false,
            elapsed: std::time::Duration::ZERO,
            timed_out: false,
            hk: Default::default(),
            kill_unconfirmed: false,
            probe_attempts: 1,
            probe_retry_rounds: 0,
            salvaged: false,
        },
    );
    titles.titles[3].suspected_fake = true;
    titles.guide.layout_key = "layout-a".into();
    titles.guide.recommended_ids = vec![2, 0];
    titles.guide.needs_review = false;
    titles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decide_for(scope: &str, policy: DrivePolicy, titles: &DiscTitlesDto) -> Decision {
        let settings = HeadlessSettings {
            mkv_scope: scope.into(),
            ..Default::default()
        };
        decide(&settings, policy, titles, None, |_, _, _| None).unwrap()
    }

    #[test]
    fn smart_uses_eligible_recommendations_without_changing_all_or_main() {
        let mut titles = sample_titles('F');
        for (scope, policy, ids) in [
            ("smart", DrivePolicy::Inherit, vec![2, 0]),
            ("main", DrivePolicy::Smart, vec![2, 0]),
            ("all", DrivePolicy::Inherit, vec![0, 2]),
            ("main", DrivePolicy::Inherit, vec![2]),
        ] {
            let Decision::Start(selection) = decide_for(scope, policy, &titles) else {
                panic!()
            };
            assert_eq!(selection.ids, ids);
            assert!(!selection.all);
        }
        titles.guide.needs_review = true;
        assert_eq!(
            decide_for("smart", DrivePolicy::Inherit, &titles),
            Decision::Review(ReviewReason::Ambiguous)
        );
        assert!(matches!(
            decide_for("main", DrivePolicy::Inherit, &titles),
            Decision::Start(_)
        ));
        titles.titles[3].suspected_fake = false;
        let Decision::Start(selection) = decide_for("all", DrivePolicy::Inherit, &titles) else {
            panic!()
        };
        assert!(selection.all);
        assert_eq!(selection.ids, [0, 2, 3]);
    }

    #[test]
    fn cannot_convert_empty_or_short_recommendations_to_all() {
        let mut titles = sample_titles('F');
        for ids in [
            vec![],
            vec![1],
            vec![3],
            vec![999],
            vec![2, 1],
            vec![2, 3],
            vec![2, 999],
            vec![2, 2],
        ] {
            titles.guide.recommended_ids = ids;
            assert_eq!(
                decide_for("smart", DrivePolicy::Inherit, &titles),
                Decision::Review(ReviewReason::Ambiguous)
            );
        }
        titles.titles[0].duration_seconds = None;
        titles.guide.recommended_ids = vec![2, 0];
        assert_eq!(
            decide_for("smart", DrivePolicy::Inherit, &titles),
            Decision::Review(ReviewReason::Ambiguous)
        );
    }

    #[test]
    fn smart_minimum_is_inclusive_and_repeated_disc_ids_are_ambiguous() {
        let mut titles = sample_titles('F');
        let settings = HeadlessSettings {
            min_length_seconds: 3600,
            ..Default::default()
        };
        let choose = |titles: &DiscTitlesDto| {
            decide(&settings, DrivePolicy::Smart, titles, None, |_, _, _| None).unwrap()
        };
        assert!(matches!(choose(&titles), Decision::Start(_)));
        titles.titles[0].duration_seconds = Some(3599);
        assert_eq!(choose(&titles), Decision::Review(ReviewReason::Ambiguous));
        assert!(validate_ids(&titles, &[0]).is_ok());
        titles.titles[0].duration_seconds = Some(3600);
        titles.titles[1].id = 0;
        assert_eq!(choose(&titles), Decision::Review(ReviewReason::Ambiguous));
        assert!(validate_ids(&titles, &[0]).is_err());
        titles.titles[1].suspected_fake = true;
        assert!(validate_ids(&titles, &[0]).is_err());
    }

    #[test]
    fn smart_requires_complete_probe_but_explicit_choices_remain_available() {
        for salvaged in [false, true] {
            let mut titles = sample_titles('F');
            titles.salvaged = salvaged;
            if !salvaged {
                titles.disc.titles_count = Some(titles.titles.len() as u32 + 1);
            }
            for (scope, policy) in [("smart", DrivePolicy::Inherit), ("all", DrivePolicy::Smart)] {
                assert_eq!(
                    decide_for(scope, policy, &titles),
                    Decision::Review(ReviewReason::Ambiguous)
                );
            }
            for scope in ["all", "main"] {
                assert!(matches!(
                    decide_for(scope, DrivePolicy::Inherit, &titles),
                    Decision::Start(_)
                ));
            }
            let choice = Selection {
                layout_key: titles.guide.layout_key.clone(),
                ids: vec![1],
                all: false,
                expires_at: Some(Instant::now() + std::time::Duration::from_secs(60)),
            };
            assert_eq!(
                decide(
                    &HeadlessSettings::default(),
                    DrivePolicy::Smart,
                    &titles,
                    Some(&choice),
                    |_, _, _| panic!()
                )
                .unwrap(),
                Decision::Start(choice)
            );
        }
    }

    #[test]
    fn review_reasons_and_explicit_revalidation_do_not_loop() {
        let mut titles = sample_titles('F');
        let settings = HeadlessSettings::default();
        assert_eq!(
            decide_for("all", DrivePolicy::Review, &titles),
            Decision::Review(ReviewReason::Manual)
        );
        assert_eq!(
            decide(
                &settings,
                DrivePolicy::Inherit,
                &titles,
                None,
                |layout, mode, ids| {
                    assert_eq!((layout, mode), ("layout-a", "mkv"));
                    assert_eq!(ids, [0, 2]);
                    Some("bd-42".into())
                }
            )
            .unwrap(),
            Decision::Review(ReviewReason::Duplicate("bd-42".into()))
        );
        titles.similar_long_titles = Some(20);
        for scope in ["main", "all", "smart"] {
            assert_eq!(
                decide_for(scope, DrivePolicy::Inherit, &titles),
                Decision::Review(ReviewReason::Similar)
            );
        }
        let mut choice = Selection {
            layout_key: titles.guide.layout_key.clone(),
            ids: vec![0, 2],
            all: false,
            expires_at: Some(Instant::now() + std::time::Duration::from_secs(60)),
        };
        let check = |titles: &DiscTitlesDto, choice: &Selection| {
            decide(
                &settings,
                DrivePolicy::Review,
                titles,
                Some(choice),
                |_, _, _| panic!("确认后不再查重"),
            )
        };
        assert_eq!(
            check(&titles, &choice).unwrap(),
            Decision::Start(choice.clone())
        );
        for invalid in [vec![], vec![2, 2], vec![3], vec![2, 30]] {
            assert!(
                validate_ids(&titles, &invalid)
                    .unwrap_err()
                    .contains("HEADLESS_INVALID_TITLE_IDS")
            );
        }
        titles.titles[2].suspected_fake = true;
        assert!(
            check(&titles, &choice)
                .unwrap_err()
                .contains("HEADLESS_INVALID_TITLE_IDS")
        );
        titles.titles[2].suspected_fake = false;
        titles.guide.layout_key = "different-disc".into();
        assert!(
            check(&titles, &choice)
                .unwrap_err()
                .contains("HEADLESS_REVIEW_STALE")
        );
        choice.layout_key = titles.guide.layout_key.clone();
        choice.expires_at = Some(Instant::now());
        assert!(
            check(&titles, &choice)
                .unwrap_err()
                .contains("HEADLESS_REVIEW_STALE")
        );
    }
}
