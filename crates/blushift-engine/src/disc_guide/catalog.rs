//! Read-only TheDiscDB snapshot. The size index is small enough to search directly.
//! Decompress the metadata only after finding plausible anchors, and deserialize
//! only their discs. Never treat a volume label or a MakeMKV title ID as a disc ID.
use super::{DiscEdition, DiscGuide, DiscGuideMatch, FEATURE_SECONDS};
use crate::makemkv::{DiscTitleDto, MediaKind};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read};
use std::ops::Range;
use std::sync::OnceLock;

const DATA: &[u8] = include_bytes!("../../data/disc-catalog/catalog.zip");
const MAX_JSON: usize = 64 * 1024 * 1024;
const MIN_ANCHOR_SIZE: u64 = 32 * 1024 * 1024;
const SHORT_SECONDS: u32 = 120;

fn extract(name: &str, limit: usize) -> Option<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(DATA)).ok()?;
    let entry = archive.by_name(name).ok()?;
    let size = usize::try_from(entry.size()).ok()?;
    if size > limit {
        return None;
    }
    let mut bytes = Vec::with_capacity(size);
    entry.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() == size).then_some(bytes)
}

struct Index {
    offsets: Vec<Range<usize>>,
    by_size: Vec<(u64, usize)>,
}

fn next<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
    let (field, rest) = data.split_first_chunk::<N>()?;
    *data = rest;
    Some(*field)
}

impl Index {
    fn parse(raw: &[u8]) -> Option<Self> {
        let mut data = raw.strip_prefix(b"BSGUIDE1")?;
        let count = u32::from_le_bytes(next(&mut data)?) as usize;
        if count > data.len() / 12 {
            return None;
        }
        let mut offsets = Vec::with_capacity(count);
        let mut by_size = Vec::with_capacity(data.len() / 8);
        for i in 0..count {
            let offset = u32::from_le_bytes(next(&mut data)?) as usize;
            let len = u32::from_le_bytes(next(&mut data)?) as usize;
            let end = offset.checked_add(len)?;
            if end > MAX_JSON || len == 0 {
                return None;
            }
            offsets.push(offset..end);
            let sizes = u32::from_le_bytes(next(&mut data)?);
            for _ in 0..sizes {
                by_size.push((u64::from_le_bytes(next(&mut data)?), i));
            }
        }
        if !data.is_empty() {
            return None;
        }
        by_size.sort_unstable();
        Some(Self { offsets, by_size })
    }

    fn candidates(&self, size: u64) -> &[(u64, usize)] {
        let start = self.by_size.partition_point(|(bytes, _)| *bytes < size);
        let end = self.by_size.partition_point(|(bytes, _)| *bytes <= size);
        &self.by_size[start..end]
    }
}

fn index() -> Option<&'static Index> {
    static INDEX: OnceLock<Option<Index>> = OnceLock::new();
    INDEX
        .get_or_init(|| Index::parse(&extract("index.bin", 8 * 1024 * 1024)?))
        .as_ref()
}

fn data() -> Option<&'static [u8]> {
    static JSON: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    JSON.get_or_init(|| extract("catalog.json", MAX_JSON))
        .as_deref()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Disc {
    name: String,
    release: String,
    disc: String,
    format: String,
    titles: Vec<Title>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Title {
    source: String,
    segments: String,
    duration: u32,
    size: u64,
    #[serde(rename = "type")]
    kind: String,
    name: String,
    season: String,
    episode: String,
    chapters: Vec<String>,
}

fn number(text: &str) -> Option<u32> {
    let n: u32 = text.trim().parse().ok()?;
    (n <= 9999).then_some(n)
}

impl Title {
    // Some editions file a full bonus episode under Extra with no episode
    // number. Limit this exception to explicit, standalone catalog tags.
    fn unnumbered_special(&self) -> bool {
        matches!(self.kind.as_str(), "Extra" | "Other")
            && self.duration >= FEATURE_SECONDS
            && ["OVA", "OAV", "OAD"]
                .iter()
                .any(|tag| self.name.trim().eq_ignore_ascii_case(tag))
    }

    fn same_source_size_and_duration(&self, observed: &DiscTitleDto) -> bool {
        if self.size == 0
            || self.duration == 0
            || observed.size_bytes != Some(self.size)
            || observed.duration_seconds != Some(self.duration)
            || self.source.is_empty()
        {
            return false;
        }
        let source = observed.source_mpls_raw.as_deref().unwrap_or("").trim();
        self.source.eq_ignore_ascii_case(source)
            || (source.is_empty()
                && observed
                    .source_mpls
                    .is_some_and(|id| self.source.eq_ignore_ascii_case(&format!("{id:05}.mpls"))))
    }

    fn matches(&self, observed: &DiscTitleDto, dvd: bool) -> bool {
        if !self.same_source_size_and_duration(observed) {
            return false;
        }
        let observed_segments = observed.segment_map.as_deref().unwrap_or("").trim();
        if observed_segments.is_empty() || self.segments.is_empty() {
            return dvd && observed_segments.is_empty() && self.segments.is_empty();
        }
        self.segments
            .split(',')
            .map(str::trim)
            .eq(observed_segments.split(',').map(str::trim))
    }

    fn mapped(&self, title_id: u32) -> DiscGuideMatch {
        let range = self.episode.split_once('-');
        let (episode, end_episode) = match range {
            Some((a, b)) => match (number(a), number(b)) {
                (Some(a), Some(b)) if a > 0 && a < b => (Some(a), Some(b)),
                _ => (None, None),
            },
            None => (number(&self.episode).filter(|&v| v > 0), None),
        };
        DiscGuideMatch {
            title_id,
            name: self.name.clone(),
            kind: if self.unnumbered_special() {
                "Special".into()
            } else {
                self.kind.clone()
            },
            season: if self.unnumbered_special() {
                Some(0)
            } else {
                number(&self.season)
            },
            episode,
            end_episode,
            chapter_names: self.chapters.clone(),
        }
    }
}

struct Candidate {
    weight: u64,
    // An exact layout can compete with another release even if its curator
    // tagged all the same footage as extras or left the names blank.
    matches: Option<Vec<DiscGuideMatch>>,
}

fn score(disc: &Disc, titles: &[DiscTitleDto], shorts_only: bool) -> Option<Candidate> {
    let dvd = disc.format == "DVD";
    let mut entries = BTreeMap::<u64, Vec<&Title>>::new();
    for item in &disc.titles {
        entries.entry(item.size).or_default().push(item);
    }
    let mut seen = HashSet::new();
    let mut matches = Vec::new();
    let mut weight = 0u64;
    let mut unique = true;
    let mut anchors = HashSet::new();
    let mut programs = HashSet::new();
    let minimum = if shorts_only {
        SHORT_SECONDS
    } else {
        FEATURE_SECONDS
    };
    for observed in titles.iter().filter(|t| !t.suspected_fake) {
        let seconds = observed.duration_seconds.unwrap_or_default();
        let significant = seconds >= minimum;
        let mut candidates = entries
            .get(&observed.size_bytes.unwrap_or(0))
            .into_iter()
            .flatten()
            .copied()
            .filter(|item| item.matches(observed, dvd));
        let Some(item) = candidates.next() else {
            // A common trailer/extra cannot identify a whole disc. Never suggest a
            // different pressing when even one feature disagrees with the catalog.
            if significant {
                return None;
            }
            continue;
        };
        if candidates.next().is_some() || !seen.insert((item.source.as_str(), item.size)) {
            unique = false;
        }
        if significant && item.size >= MIN_ANCHOR_SIZE {
            anchors.insert(item.size);
            let program = if shorts_only {
                matches!(item.kind.as_str(), "Episode" | "Short")
            } else {
                matches!(item.kind.as_str(), "MainMovie" | "Episode" | "Music")
                    || item.unnumbered_special()
            };
            if program {
                programs.insert(item.size);
            }
        }
        weight += u64::from(seconds);
        if !item.kind.is_empty() || !item.chapters.is_empty() {
            matches.push(item.mapped(observed.id));
        }
    }
    // A common trailer must never identify an edition on its own. On discs
    // without a long feature require two independently sized short programs.
    let required = if shorts_only { 2 } else { 1 };
    (anchors.len() >= required).then(|| Candidate {
        weight,
        matches: (unique && programs.len() >= required).then_some(matches),
    })
}

// A partial scan can still match a known edition. Keep its labels for manual
// review, but do not interpret a subset of a season as a complete capture.
// A continuous cut and the individual episodes cover the same episode numbers.
fn complete_program(disc: &Disc, matches: &[DiscGuideMatch]) -> bool {
    let mut observed = HashSet::new();
    for item in matches.iter().filter(|item| item.kind == "Episode") {
        let (Some(season), Some(start)) = (item.season, item.episode) else {
            return false;
        };
        let end = item.end_episode.unwrap_or(start);
        if end.saturating_sub(start) > 256 {
            return false;
        }
        observed.extend((start..=end).map(|episode| (season, episode)));
    }
    let mut expected_movies = 0;
    for entry in &disc.titles {
        if entry.unnumbered_special() {
            return false;
        }
        if entry.kind == "MainMovie" {
            expected_movies += 1;
        } else if entry.kind == "Episode" {
            let Some(season) = number(&entry.season) else {
                return false;
            };
            let (a, b) = entry
                .episode
                .split_once('-')
                .unwrap_or((&entry.episode, &entry.episode));
            let (Some(start), Some(end)) = (number(a), number(b)) else {
                return false;
            };
            if start == 0
                || end < start
                || end - start > 256
                || !(start..=end).all(|episode| observed.contains(&(season, episode)))
            {
                return false;
            }
        }
    }
    expected_movies
        == matches
            .iter()
            .filter(|item| item.kind == "MainMovie")
            .count()
}

pub(super) fn enrich(guide: &mut DiscGuide, titles: &[DiscTitleDto], media: MediaKind) {
    if titles.len() > 4096 || media == MediaKind::Cd {
        return;
    }
    let shorts_only = !titles
        .iter()
        .any(|t| !t.suspected_fake && t.duration_seconds.unwrap_or_default() >= FEATURE_SECONDS);
    let minimum = if shorts_only {
        SHORT_SECONDS
    } else {
        FEATURE_SECONDS
    };
    let Some((size, anchor)) = titles
        .iter()
        .filter(|t| !t.suspected_fake && t.duration_seconds.unwrap_or(0) >= minimum)
        .filter_map(|t| Some((t.size_bytes?, t)))
        .max_by_key(|(size, _)| *size)
        .filter(|(size, _)| *size >= MIN_ANCHOR_SIZE)
    else {
        return;
    };
    let Some(index) = index() else { return };
    let candidates = index.candidates(size);
    if candidates.is_empty() {
        return;
    }
    if candidates.len() > 64 {
        guide.ambiguous_edition = true;
        guide.needs_review = true;
        return;
    }
    let Some(bytes) = data() else { return };
    let mut best = 0;
    for &(_, i) in candidates {
        let Some(row) = bytes.get(index.offsets[i].clone()) else {
            continue;
        };
        let Ok(disc) = serde_json::from_slice::<Disc>(row) else {
            continue;
        };
        let dvd = disc.format == "DVD";
        if (media == MediaKind::BluRay && dvd) || (media == MediaKind::Dvd && !dvd) {
            continue;
        }
        let Some(candidate) = score(&disc, titles, shorts_only) else {
            // A known alternate playlist with a missing or conflicting segment
            // map must not look like an unrelated, unambiguous single feature.
            // A later complete match can still settle the edition.
            if best == 0
                && disc
                    .titles
                    .iter()
                    .any(|item| item.same_source_size_and_duration(anchor))
            {
                guide.needs_review = true;
            }
            continue;
        };
        if candidate.weight < best {
            continue;
        }
        guide.ambiguous_edition = candidate.weight == best;
        best = candidate.weight;
        let Some(matches) = candidate.matches.filter(|_| !guide.ambiguous_edition) else {
            guide.needs_review = true;
            guide.edition = None;
            guide.matches.clear();
            continue;
        };
        guide.needs_review = !complete_program(&disc, &matches);
        guide.matches = matches;
        guide.edition = Some(DiscEdition {
            name: disc.name,
            release: disc.release,
            disc: disc.disc,
            format: disc.format,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_matches_manifest_and_index_is_bounded() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../data/disc-catalog/manifest.json")).unwrap();
        assert_eq!(
            manifest["files"]["catalog.zip"]["sha256"],
            crate::cd::log::sha256_hex(DATA)
        );
        let bytes = data().unwrap();
        let index = index().unwrap();
        assert_eq!(
            manifest["counts"]["discs"].as_u64(),
            Some(index.offsets.len() as u64)
        );
        assert_eq!(
            manifest["counts"]["indexed_sizes"].as_u64(),
            Some(index.by_size.len() as u64)
        );
        assert!(
            index
                .offsets
                .iter()
                .all(|r| bytes.get(r.start) == Some(&b'{') && bytes.get(r.end - 1) == Some(&b'}'))
        );
        assert!(Index::parse(b"BSGUIDE1\xff\xff\xff\xff").is_none());
        assert!(Index::parse(b"BSGUIDE1\x00\x00\x00\x00x").is_none());
    }

    #[test]
    fn range_errors_do_not_turn_compilations_into_a_single_episode() {
        for episode in ["1-", "7-2", "1-2-3", "65536", "1,2", "0"] {
            let item = Title {
                episode: episode.into(),
                ..Default::default()
            };
            assert_eq!(item.mapped(8).episode, None);
        }
    }

    #[test]
    fn replaying_the_snapshot_never_assigns_a_different_edition() {
        let data = data().unwrap();
        for range in &index().unwrap().offsets {
            let disc: Disc = serde_json::from_slice(&data[range.clone()]).unwrap();
            let media = if disc.format == "DVD" {
                MediaKind::Dvd
            } else {
                MediaKind::BluRay
            };
            let titles = disc
                .titles
                .iter()
                .enumerate()
                .map(|(id, item)| {
                    let mut title = crate::disc_guide::tests::title(
                        id as u32,
                        0,
                        &item.segments,
                        item.duration,
                        item.size,
                    );
                    title.source_mpls = item
                        .source
                        .strip_suffix(".mpls")
                        .and_then(|v| v.parse().ok());
                    title.source_mpls_raw = Some(item.source.clone());
                    title
                })
                .collect::<Vec<_>>();
            let mut guide = DiscGuide::default();
            enrich(&mut guide, &titles, media);
            if guide.ambiguous_edition {
                assert!(guide.needs_review && guide.matches.is_empty() && guide.edition.is_none());
            }
            if let Some(found) = guide.edition {
                assert_eq!(
                    found,
                    DiscEdition {
                        name: disc.name,
                        release: disc.release,
                        disc: disc.disc,
                        format: disc.format,
                    }
                );
            }
        }
    }
}
