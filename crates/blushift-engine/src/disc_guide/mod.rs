//! Shared planning for desktop, CLI, WebUI and unattended runs.
//! Suggestions never remove titles or change MakeMKV's own fake-title verdicts.
mod catalog;
#[cfg(test)]
mod tests;

use crate::disc::bdmt::DiscLabel;
use crate::makemkv::{DiscTitleDto, MediaKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

const FEATURE_SECONDS: u32 = 600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DiscGuide {
    pub layout_key: String,
    pub recommended_ids: Vec<u32>,
    pub strategy: Selection,
    pub needs_review: bool,
    pub groups: Vec<Compilation>,
    pub labels: Vec<DiscLabel>,
    pub edition: Option<DiscEdition>,
    pub matches: Vec<DiscGuideMatch>,
    pub ambiguous_edition: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Selection {
    #[default]
    Features,
    Episode,
    Movie,
    Compilation,
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compilation {
    pub compilation: u32,
    /// Playback order, which may differ from extraction/title order.
    pub parts: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscEdition {
    pub name: String,
    pub release: String,
    pub disc: String,
    pub format: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscGuideMatch {
    pub title_id: u32,
    pub kind: String,
    pub name: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub end_episode: Option<u32>,
    pub chapter_names: Vec<String>,
}

impl DiscGuide {
    pub fn display_name(&self) -> Option<&str> {
        self.edition
            .as_ref()
            .map(|d| d.name.as_str())
            .or_else(|| self.labels.first().map(|d| d.name.as_str()))
    }
}

/// A layout key detects a changed title table without relying on a drive path,
/// translated text, or persisted metadata. It is never proof of byte identity.
fn layout_key(media: MediaKind, disc_id: Option<&str>, titles: &[DiscTitleDto]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"blushift/title-layout/v1");
    hash.update(serde_json::to_vec(&(media, disc_id)).unwrap_or_default());
    let mut strong = false;
    for t in titles {
        strong |= t.duration_seconds.is_some_and(|s| s >= 60)
            && t.size_bytes.is_some_and(|b| b > 0)
            && (t.source_mpls.is_some()
                || t.source_mpls_raw.as_ref().is_some_and(|v| !v.is_empty()));
        hash.update(
            serde_json::to_vec(&(
                t.id,
                t.duration_seconds,
                t.size_bytes,
                t.chapters,
                t.source_mpls,
                &t.source_mpls_raw,
                &t.segment_map,
                t.video_streams,
                t.audio_streams,
                t.subtitle_streams,
                &t.video_codec,
                &t.video_resolution,
                t.suspected_fake,
            ))
            .unwrap_or_default(),
        );
    }
    let prefix = if strong { "v1:" } else { "weak:" };
    format!(
        "{prefix}{}",
        crate::hash_manifest::hex_lower(&hash.finalize())
    )
}

fn segments(title: &DiscTitleDto) -> Option<Vec<u32>> {
    let raw = title.segment_map.as_deref()?;
    if raw.is_empty() || raw.len() > 4096 {
        return None;
    }
    let map = raw
        .split(',')
        .map(|s| {
            let s = s.trim();
            if s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<u32>().ok()
        })
        .collect::<Option<Vec<_>>>()?;
    if map.len() > 256 || map.iter().copied().collect::<HashSet<_>>().len() != map.len() {
        return None;
    }
    Some(map)
}

/// An exact episode range in the same edition can explain a short, unlisted
/// studio card after the last episode. Never infer this from duration alone.
fn catalog_group(
    range: &DiscGuideMatch,
    matches: &[DiscGuideMatch],
    titles: &[DiscTitleDto],
) -> Option<Compilation> {
    let (season, first, end) = (range.season?, range.episode?, range.end_episode?);
    if range.kind != "Episode" || end <= first || end - first > 255 {
        return None;
    }
    let whole = titles
        .iter()
        .find(|t| t.id == range.title_id && !t.suspected_fake)?;
    let clips = segments(whole)?;
    let mut parts = Vec::new();
    let mut offset = 0;
    let mut duration = 0u64;
    let mut size = 0u64;
    for episode in first..=end {
        let mut candidates = matches.iter().filter(|m| {
            m.kind == "Episode"
                && m.season == Some(season)
                && m.episode == Some(episode)
                && m.end_episode.is_none()
        });
        let id = candidates.next()?.title_id;
        if candidates.next().is_some() {
            return None;
        }
        let part = titles.iter().find(|t| t.id == id && !t.suspected_fake)?;
        let segment = segments(part)?;
        if !clips.get(offset..)?.starts_with(&segment)
            || part.video_streams != whole.video_streams
            || part.audio_streams != whole.audio_streams
            || part.subtitle_streams != whole.subtitle_streams
            || part.video_codec != whole.video_codec
            || part.video_resolution != whole.video_resolution
        {
            return None;
        }
        offset += segment.len();
        duration += u64::from(part.duration_seconds?);
        size = size.checked_add(part.size_bytes?)?;
        parts.push(id);
    }
    let residual = i128::from(whole.duration_seconds?) - i128::from(duration);
    let tolerance = parts.len() as i128;
    let tail = clips.len().checked_sub(offset)?;
    if tail > 1
        || residual < -tolerance
        || residual > tolerance + if tail == 1 { 10 } else { 0 }
        || whole.size_bytes?.abs_diff(size) > whole.size_bytes? / 100
    {
        return None;
    }
    Some(Compilation {
        compilation: whole.id,
        parts,
    })
}

fn compilations(titles: &[DiscTitleDto]) -> Vec<Compilation> {
    if titles.len() > 4096 {
        return Vec::new();
    }
    let mapped = titles
        .iter()
        .filter(|t| {
            !t.suspected_fake
                && t.duration_seconds.is_some_and(|v| v > 0)
                && t.size_bytes.is_some_and(|v| v > 0)
        })
        .filter_map(|t| Some((t, segments(t)?)))
        .collect::<Vec<_>>();
    let mut starts = HashMap::<u32, Vec<usize>>::new();
    for (i, (_, parts)) in mapped.iter().enumerate() {
        starts.entry(parts[0]).or_default().push(i);
    }
    let mut groups = Vec::new();
    // Prefer a complete ordered partition. Reject ambiguous/looped clips, different
    // cuts and alternate audio/video layouts. A tiny end card is kept selectable.
    'next: for &(whole, ref map) in &mapped {
        if whole.source_mpls.is_none()
            || map.len() < 2
            || whole.duration_seconds.unwrap_or(0) < 1200
        {
            continue;
        }
        let mut parts = Vec::new();
        let mut offset = 0;
        let mut seconds = 0u64;
        let mut bytes = 0u64;
        let mut tail = 0;
        while offset < map.len() {
            let Some(indices) = starts.get(&map[offset]) else {
                continue 'next;
            };
            if indices.len() > 64 {
                continue 'next;
            }
            let mut candidates = indices.iter().map(|i| &mapped[*i]).filter(|(t, clips)| {
                t.id != whole.id && clips.len() < map.len() && map[offset..].starts_with(clips)
            });
            let Some((piece, clips)) = candidates.next() else {
                continue 'next;
            };
            if candidates.next().is_some() {
                continue 'next;
            }
            let duration = piece.duration_seconds.unwrap_or(0);
            offset += clips.len();
            if duration >= FEATURE_SECONDS && piece.source_mpls.is_some() {
                if tail != 0
                    || piece.video_streams != whole.video_streams
                    || piece.audio_streams != whole.audio_streams
                    || piece.subtitle_streams != whole.subtitle_streams
                    || piece.video_codec != whole.video_codec
                    || piece.video_resolution != whole.video_resolution
                {
                    continue 'next;
                }
                parts.push(piece.id);
            } else {
                tail += duration;
                if parts.is_empty() || tail > 10 {
                    continue 'next;
                }
            }
            bytes = bytes.saturating_add(piece.size_bytes.unwrap_or(0));
            seconds += u64::from(duration);
        }
        let size = whole.size_bytes.unwrap_or(0);
        if parts.len() >= 2
            && seconds.abs_diff(u64::from(whole.duration_seconds.unwrap_or(0)))
                <= parts.len() as u64
            && size.abs_diff(bytes) <= size / 100
        {
            groups.push(Compilation {
                compilation: whole.id,
                parts,
            });
        }
    }
    groups
}

pub fn analyze(
    media: MediaKind,
    disc_id: Option<&str>,
    titles: &[DiscTitleDto],
    similar: bool,
) -> DiscGuide {
    let mut guide = DiscGuide {
        layout_key: layout_key(media, disc_id, titles),
        groups: compilations(titles),
        ..Default::default()
    };
    if media != MediaKind::Cd {
        catalog::enrich(&mut guide, titles, media);
        for range in guide.matches.iter().filter(|m| m.end_episode.is_some()) {
            if !guide.groups.iter().any(|g| g.compilation == range.title_id)
                && let Some(group) = catalog_group(range, &guide.matches, titles)
            {
                guide.groups.push(group);
            }
        }
    }
    let eligible = titles
        .iter()
        .filter(|t| !t.suspected_fake && t.duration_seconds.unwrap_or(0) > 0);
    let longest = eligible
        .clone()
        .max_by_key(|t| (t.duration_seconds, std::cmp::Reverse(t.id)));
    let mut features = eligible
        .filter(|t| t.duration_seconds.unwrap_or(0) >= FEATURE_SECONDS)
        .map(|t| t.id)
        .collect::<Vec<_>>();
    let shorts_only = features.is_empty();
    if shorts_only {
        // Never silently reduce an entire disc of shorts to its longest clip.
        // Keep a manual starting point even when no catalog entries are usable.
        guide.needs_review = true;
        features.extend(longest.map(|t| t.id));
    }
    if similar || features.is_empty() {
        guide.needs_review = true;
        guide.strategy = Selection::Review;
        return guide;
    }

    let mut episodes = guide
        .matches
        .iter()
        .filter(|m| m.kind == "Episode" && m.season.is_some() && m.episode.is_some())
        .collect::<Vec<_>>();
    episodes.sort_by_key(|m| (m.season, m.episode, m.end_episode));
    let main = guide
        .matches
        .iter()
        .filter(|m| m.kind == "MainMovie")
        .map(|m| m.title_id)
        .collect::<Vec<_>>();
    let grouped: HashSet<_> = guide.groups.iter().map(|g| g.compilation).collect();
    let mut chosen = Vec::new();
    guide.needs_review |= guide.ambiguous_edition
        || !guide.layout_key.starts_with("v1:")
        || titles.iter().map(|t| t.id).collect::<HashSet<_>>().len() != titles.len();
    if !episodes.is_empty() && main.is_empty() {
        let mut covered = HashSet::<(u32, u32)>::new();
        for m in episodes {
            if grouped.contains(&m.title_id) {
                continue;
            }
            let first = m.episode.unwrap();
            let last = m.end_episode.unwrap_or(first);
            if last - first > 256 || (first..=last).any(|e| !covered.insert((m.season.unwrap(), e)))
            {
                guide.needs_review = true;
                continue;
            }
            if m.end_episode.is_some() {
                guide.strategy = Selection::Compilation;
            }
            chosen.push(m.title_id);
        }
        if guide.strategy == Selection::Features {
            guide.strategy = Selection::Episode;
        }
        // The catalog can label a range but omit one or more individual rows.
        // Use the structural partition only when all of its members were assigned.
        if guide
            .groups
            .iter()
            .any(|g| !g.parts.iter().all(|id| chosen.contains(id)))
        {
            guide.needs_review = true;
        }
    } else if main.len() == 1 && episodes.is_empty() {
        guide.strategy = Selection::Movie;
        chosen = main;
    } else if shorts_only && main.is_empty() {
        chosen.extend(
            guide
                .matches
                .iter()
                .filter(|m| m.kind == "Short")
                .map(|m| m.title_id),
        );
    } else if guide.groups.len() == 1 && main.is_empty() {
        guide.strategy = Selection::Episode;
        chosen.clone_from(&guide.groups[0].parts);
    }
    if chosen.is_empty() {
        chosen = features.clone();
        guide.needs_review |=
            chosen.len() != 1 || !guide.groups.is_empty() || !guide.matches.is_empty();
    } else if features.iter().any(|id| {
        !chosen.contains(id)
            && !grouped.contains(id)
            && !guide.matches.iter().any(|m| {
                m.title_id == *id && !matches!(m.kind.as_str(), "Episode" | "MainMovie" | "")
            })
    }) {
        // Preserve unmatched material. Only the operator can identify ambiguous cuts.
        guide.needs_review = true;
    }
    // Keep an explicitly tagged OVA visible even when the disc has regular
    // episodes too. There is no reliable season-zero number to assign here.
    for special in guide.matches.iter().filter(|m| m.kind == "Special") {
        if !chosen.contains(&special.title_id) {
            chosen.push(special.title_id);
        }
        guide.needs_review = true;
    }
    if titles.iter().any(|t| {
        !t.suspected_fake
            && (t.duration_seconds.is_none()
                || (chosen.contains(&t.id)
                    && (t.size_bytes.unwrap_or(0) == 0
                        || (t.source_mpls.is_none()
                            && t.source_mpls_raw.as_deref().unwrap_or("").trim().is_empty()))))
    }) {
        guide.needs_review = true;
    }
    if guide.needs_review {
        guide.strategy = Selection::Review;
    }
    guide.recommended_ids = chosen;
    guide
}
