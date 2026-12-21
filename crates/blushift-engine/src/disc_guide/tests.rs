use super::*;

pub(super) fn title(id: u32, playlist: u32, map: &str, seconds: u32, size: u64) -> DiscTitleDto {
    DiscTitleDto {
        id,
        name: None,
        duration_seconds: Some(seconds),
        duration_raw: None,
        duration_label: String::new(),
        size_bytes: Some(size),
        size_string: None,
        chapters: None,
        source_mpls: Some(playlist),
        source_mpls_raw: Some(format!("{playlist:05}.mpls")),
        segment_map: Some(map.into()),
        output_name: Some(format!("t{id:02}.mkv")),
        suspected_fake: false,
        fake_reasons: vec![],
        fake_reports: vec![],
        video_streams: 1,
        audio_streams: 2,
        subtitle_streams: 1,
        video_resolution: None,
        video_codec: None,
    }
}

fn plan(titles: &[DiscTitleDto]) -> DiscGuide {
    analyze(MediaKind::BluRay, Some("SAME_LABEL"), titles, false)
}

#[test]
fn independently_numbered_titles_and_play_all_are_alternatives() {
    let mut titles = vec![
        title(8, 9, "11,12,13", 2885, 2001),
        title(7, 10, "12", 1440, 1000),
        title(5, 11, "11", 1440, 1000),
        title(2, 12, "13", 5, 1),
    ];
    let guide = plan(&titles);
    assert_eq!(guide.recommended_ids, [5, 7]);
    assert_eq!(guide.groups[0].compilation, 8);
    assert!(!guide.needs_review);
    for i in 0..4 {
        let mut changed = titles.clone();
        match i {
            0 => changed[0].segment_map = Some("11,11,13".into()),
            1 => changed[1].audio_streams += 1,
            2 => changed[1].size_bytes = Some(400),
            _ => changed[1].duration_seconds = Some(1320),
        }
        let other = plan(&changed);
        assert!(other.groups.is_empty());
        assert!(other.needs_review);
        assert_ne!(other.layout_key, guide.layout_key);
    }
    titles[2].suspected_fake = true;
    assert!(!plan(&titles).recommended_ids.contains(&5));
    let clustered = analyze(MediaKind::BluRay, None, &titles, true);
    assert!(clustered.needs_review && clustered.recommended_ids.is_empty());
}

#[test]
fn frieren_first_bluray_disc_chooses_17_to_22_without_credits_or_compilation() {
    let mut titles = vec![title(10, 8, "14,15,16,17,18,19,25", 8837, 42837540864)];
    for (index, size) in [
        7121707008,
        7119194112,
        7158183936,
        7221786624,
        7150774272,
        7062140928u64,
    ]
    .into_iter()
    .enumerate()
    {
        let n = index as u32;
        titles.push(title(
            31 + n,
            9 + n,
            &(14 + n).to_string(),
            if n == 3 { 1471 } else { 1472 },
            size,
        ));
    }
    titles.push(title(
        70,
        22,
        "27,59,60,61,62,63,64,65,66,67,68",
        859,
        3377885184,
    ));
    let mut tail = title(99, 25, "25", 5, 3753984);
    tail.source_mpls = None;
    tail.source_mpls_raw = Some("00025.m2ts".into());
    titles.push(tail);
    let guide = plan(&titles);
    assert_eq!(guide.recommended_ids, [31, 32, 33, 34, 35, 36]);
    assert_eq!(guide.strategy, Selection::Episode);
    assert!(guide.edition.unwrap().name.starts_with("Frieren"));
    assert_eq!(
        guide
            .matches
            .iter()
            .find(|m| m.title_id == 31)
            .unwrap()
            .episode,
        Some(17)
    );
    titles.pop();
    let without_tail = plan(&titles);
    assert_eq!(without_tail.recommended_ids, [31, 32, 33, 34, 35, 36]);
    assert!(!without_tail.needs_review);
    titles[1].audio_streams += 1;
    assert!(plan(&titles).needs_review);
    titles[1].audio_streams -= 1;
    titles[1].segment_map = Some("14,24".into());
    assert!(plan(&titles).edition.is_none());
}

#[test]
fn partial_season_keeps_labels_but_requires_review_even_when_tcount_is_consistent() {
    let subset = plan(&[
        title(5, 9, "14", 1472, 7121707008),
        title(8, 11, "16", 1472, 7158183936),
    ]);
    assert!(subset.edition.is_some());
    assert!(subset.needs_review);
    assert_eq!(
        subset.matches.iter().map(|m| m.episode).collect::<Vec<_>>(),
        [Some(17), Some(19)]
    );
    assert_eq!(subset.strategy, Selection::Review);
    let full = plan(&[title(2, 8, "14,15,16,17,18,19,25", 8837, 42837540864)]);
    assert!(!full.needs_review);
    assert_eq!(full.strategy, Selection::Compilation);
}

#[test]
fn one_playlist_preserves_ranges_and_concert_names_only_for_exact_layouts() {
    let eva = plan(&[title(0, 0, "0,1,2,3,4,5,6,14", 10151, 46287759360)]);
    assert_eq!(eva.strategy, Selection::Compilation);
    assert_eq!(eva.matches[0].end_episode, Some(7));
    let mut concert = title(0, 0, "0", 8311, 42959732736);
    let live = plan(&[concert.clone()]);
    assert_eq!(live.strategy, Selection::Movie);
    assert_eq!(live.matches[0].chapter_names.len(), 41);
    concert.duration_seconds = Some(8310);
    assert!(plan(&[concert]).matches.is_empty());
}

#[test]
fn cowboy_bebop_is_ordered_by_episode_even_with_scrambled_ids() {
    let mut titles = vec![title(
        1,
        8,
        "14,15,16,17,18,19,20,21,22,25",
        13119,
        43135598592,
    )];
    for (i, (seconds, size)) in [
        (1482, 5082789888),
        (1335, 4434733056),
        (1479, 4817651712),
        (1478, 4748070912),
        (1441, 5006856192),
        (1478, 4726560768),
        (1478, 4859338752),
        (1472, 4698918912),
        (1472, 4760291328),
    ]
    .into_iter()
    .enumerate()
    {
        let n = i as u32;
        titles.push(title(19 - n, 9 + n, &(14 + n).to_string(), seconds, size));
    }
    titles.reverse();
    let guide = plan(&titles);
    assert_eq!(guide.recommended_ids, [19, 18, 17, 16, 15, 14, 13, 12, 11]);
    assert_eq!(guide.groups[0].parts, guide.recommended_ids);
    assert!(!guide.needs_review);
    assert_eq!(
        guide
            .matches
            .iter()
            .find(|m| m.title_id == 19)
            .unwrap()
            .name,
        "Asteroid Blues"
    );
    titles.remove(3);
    assert!(plan(&titles).needs_review);
}

#[test]
fn a_weak_layout_or_duplicate_ids_cannot_be_saved_unattended() {
    let mut movie = title(1, 10, "1", 6600, 500);
    movie.size_bytes = None;
    assert!(plan(&[movie]).needs_review);
    assert!(plan(&[title(1, 1, "1", 6600, 500), title(1, 2, "2", 90, 100)]).needs_review);
}

#[test]
fn ova_discs_preserve_numbered_specials_and_do_not_hide_unlisted_episodes() {
    // Fullmetal Alchemist: Brotherhood, box 1 bonus disc. The MakeMKV ids
    // intentionally run in the opposite direction from the episode numbers.
    let mut disc = vec![
        title(1, 5, "1", 759, 4258406400),
        title(12, 0, "0", 975, 3959377920),
    ];
    let bonus = plan(&disc);
    assert_eq!(bonus.recommended_ids, [12, 1]);
    assert!(bonus.needs_review, "the two OVAs alone omit eight shorts");
    assert_eq!(bonus.matches[1].season, Some(0));
    assert_eq!(bonus.matches[1].episode, Some(1));
    assert_eq!(bonus.matches[1].name, "The Blind Alchemist");

    for (index, (seconds, size)) in [
        (90, 309534720),
        (156, 619997184),
        (185, 1040449536),
        (134, 698640384),
        (153, 855822336),
        (144, 579145728),
        (123, 480565248),
        (150, 591925248),
    ]
    .into_iter()
    .enumerate()
    {
        let i = index as u32;
        let segment = if i == 0 { 3 } else { 11 + i };
        disc.push(title(20 + i, 6 + i, &segment.to_string(), seconds, size));
    }
    let full = plan(&disc);
    assert_eq!(
        full.recommended_ids,
        [12, 1, 20, 21, 22, 23, 24, 25, 26, 27]
    );
    assert!(!full.needs_review);
    assert_eq!(full.matches.last().unwrap().episode, Some(12));

    // Elfen Lied, disc 2. OVA is an unnumbered Extra and there is another
    // long making-of extra. Only the former belongs with the six episodes.
    let mut titles = vec![
        title(10, 10, "15", 1503, 5438527488),
        title(9, 9, "13", 1473, 5567416320),
        title(8, 8, "12", 1503, 5379495936),
        title(7, 7, "11", 1503, 5123702784),
        title(6, 6, "10", 1503, 5308532736),
        title(5, 5, "9", 1503, 5266796544),
        title(4, 4, "8", 1503, 5060923392),
        title(3, 3, "8,9,10,11,12,13", 8990, 31706867712),
    ];
    let mut artwork = title(2, 16, "16", 1053, 1644490752);
    artwork.source_mpls = None;
    artwork.source_mpls_raw = Some("00016.m2ts".into());
    titles.push(artwork);
    let mixed = plan(&titles);
    assert_eq!(mixed.recommended_ids, [4, 5, 6, 7, 8, 9, 10]);
    assert_eq!(mixed.matches[0].kind, "Special");
    assert_eq!(mixed.matches[0].season, Some(0));
    assert_eq!(mixed.matches[0].episode, None);
    assert!(mixed.needs_review);
    assert!(plan(&titles[1..]).needs_review);
}

#[test]
fn movie_pressings_with_equal_times_require_exact_size_and_dvd_segments_are_kept() {
    for (bytes, release) in [(24495630336, "2009-blu-ray-gb"), (24393768960, "2020-4K")] {
        let guide = plan(&[title(3, 3, "11", 6735, bytes)]);
        assert_eq!(guide.edition.unwrap().release, release);
        assert_eq!(guide.strategy, Selection::Movie);
    }
    let mut dvd = title(0, 1, "1-14,15-31,32", 6196, 6627041280);
    dvd.source_mpls = None;
    dvd.source_mpls_raw = Some("01".into());
    let guide = analyze(MediaKind::Dvd, None, std::slice::from_ref(&dvd), false);
    assert_eq!(guide.edition.unwrap().name, "10 Cloverfield Lane (2016)");
    assert_eq!(guide.strategy, Selection::Movie);
    assert!(plan(&[dvd]).edition.is_none());
}

#[test]
fn many_chapters_do_not_outweigh_a_film() {
    let mut film = title(0, 3, "11", 6735, 24495630336);
    film.chapters = Some(16);
    let mut extra = title(3, 1070, "5045,5046", 1273, 2100000000);
    extra.chapters = Some(52);
    let unknown = plan(&[film, extra]);
    assert!(unknown.needs_review);
    assert_eq!(unknown.recommended_ids, [0, 3]);
}

#[test]
fn conflicting_labels_for_identical_doctor_who_bonus_discs_do_not_break_the_tie() {
    // One box calls this a featurette, another calls it episode 7.
    let mut bonus = title(29, 52, "52", 968, 2577954816);
    bonus.source_mpls = None;
    bonus.source_mpls_raw = Some("00052.m2ts".into());
    let guide = plan(&[title(1, 251, "25", 2532, 5892538368), bonus]);
    assert!(guide.ambiguous_edition && guide.needs_review);
    assert!(guide.edition.is_none() && guide.matches.is_empty());
    assert_eq!(guide.strategy, Selection::Review);
}

#[test]
fn a_known_bonus_cannot_replace_a_missing_feature() {
    // Evangelion disc 3, with only the making-of featurette left.
    let guide = plan(&[title(7, 7, "16", 1763, 1580175360)]);
    assert!(guide.needs_review && guide.edition.is_none());
    assert_eq!(guide.strategy, Selection::Review);
    assert_eq!(guide.recommended_ids, [7]);
    // An unrelated, unknown single feature can still use Smart selection.
    let other = plan(&[title(7, 7, "16", 1763, 1580175377)]);
    assert!(!other.needs_review && other.edition.is_none());
}

#[test]
fn a_known_alternate_cut_without_segment_evidence_waits_for_review() {
    // Onward 3D and Monsters University UHD list a second cut without a segment map.
    for (seconds, size) in [(6141, 35613978624), (6258, 43796692992)] {
        let mut cut = title(1, 801, "", seconds, size);
        cut.segment_map = None;
        let guide = plan(&[cut]);
        assert!(guide.needs_review && guide.edition.is_none());
        assert_eq!(guide.recommended_ids, [1]);
    }
    // An altered segment order cannot inherit a known concert's chapter list.
    let guide = plan(&[title(5, 0, "0,1", 8311, 42959732736)]);
    assert!(guide.needs_review && guide.matches.is_empty());
    // A byte count by itself says nothing about an unrelated single title.
    let other = plan(&[title(5, 42, "0", 8311, 42959732736)]);
    assert!(!other.needs_review && other.matches.is_empty());
}

#[test]
fn short_animation_uses_multiple_episode_signatures_and_keeps_manual_review() {
    // Bluey S1. A seven-minute episode can be shorter than a trailer or bonus.
    let mut clips = vec![];
    for (id, segment, size) in [
        (4, 29, 1814587392),
        (9, 28, 1814734848),
        (1, 27, 1810421760),
    ] {
        let mut clip = title(id, segment, &segment.to_string(), 441, size);
        clip.source_mpls = None;
        clip.source_mpls_raw = Some(format!("{segment:05}.m2ts"));
        clips.push(clip);
    }
    let guide = plan(&clips);
    assert_eq!(guide.edition.unwrap().name, "Bluey (2018)");
    assert_eq!(guide.recommended_ids, [1, 9, 4]);
    assert!(guide.needs_review);
    assert_eq!(guide.matches[0].name, "Taxi");
    assert_eq!(guide.matches[0].episode, Some(25));
    let single = plan(&clips[..1]);
    assert!(single.needs_review && single.edition.is_none());
    clips[1].segment_map = Some("27".into());
    let different = plan(&clips);
    assert!(different.needs_review && different.edition.is_none());
}
