import { tr } from "../i18n/text.ts";
import { uniqueEpisodeNumbers } from "./mkvSplit.ts";
import type { OnlineEpisodeEntry } from "./mkvSplit.ts";
import type { BdTitleDto, BgmEpisodesReportDto, BgmTypeFilter, EpisodeNfoEntry, TmdbTvSeasonDto, TmdbTvSeasonSummaryDto } from "./types.ts";

export interface Episode extends OnlineEpisodeEntry {
  plot?: string | null;
  aired?: string | null;
  runtimeMinutes?: number | null;
}

export interface EpisodeCatalog {
  source: "Bangumi" | "TMDB";
  id: number;
  showTitle: string;
  season: number;
  episodes: Episode[];
  seasons?: TmdbTvSeasonSummaryDto[];
  language?: string;
  bangumiFilter?: BgmTypeFilter;
  specials?: boolean;
}

export interface EpisodeTarget {
  fileName: string;
  path: string;
  titleId?: number | null;
  /** 从零开始的建议次序。部分失败且无法绑定标题时必须手动指定。 */
  slot: number | null;
  durationSeconds?: number | null;
  compilation?: boolean;
}

export function bangumiEpisodes(report: BgmEpisodesReportDto, specials = false): Episode[] {
  return report.episodes.filter((t) => t.episodeType === Number(specials) && Number.isSafeInteger(t.number) && t.number > 0)
    .map((t) => ({
      episodeNumber: t.number, title: t.title, titleCn: t.titleCn,
      runtimeMinutes: t.durationSeconds ? Math.max(1, Math.round(t.durationSeconds / 60)) : null,
    }));
}

export function tmdbEpisodes(report: TmdbTvSeasonDto): Episode[] {
  return report.episodes.filter((t) => t.seasonNumber === report.seasonNumber && t.episodeNumber > 0)
    .map((t) => ({
      episodeNumber: t.episodeNumber, title: t.name,
      runtimeMinutes: t.runtimeMinutes, plot: t.overview, aired: t.airDate,
    }));
}

/** 抓取重试会改变输出顺序。能绑定时保留原始标题位置，失败的集保留空位。 */
export function ripEpisodeTargets(
  files: readonly { path: string; fileName: string }[],
  bindings: ReadonlyMap<string, { titleId: number } | null>,
  attempts: readonly { titleId: number | null }[],
  incomplete: boolean,
  titles: readonly Pick<BdTitleDto, "id" | "segmentMap" | "durationSeconds">[] = [],
): EpisodeTarget[] {
  const order = attempts.map((t) => t.titleId).filter((id): id is number => id !== null);
  const videos = files.filter((file) => /\.mkv$/i.test(file.path));
  const ids = videos.map((file) => bindings.get(file.path)?.titleId ?? null);
  const bound = order.length > 0 && new Set(ids).size === videos.length &&
    ids.every((id) => id !== null && order.includes(id));
  const byId = new Map(titles.map((title) => [title.id, title]));
  const sorted = videos.map((file, index) => {
    const titleId = ids[index];
    const slot = bound ? order.indexOf(titleId!) : incomplete ? null : index;
    return { ...file, titleId, slot, durationSeconds: byId.get(titleId ?? -1)?.durationSeconds };
  }).sort((a, b) => (a.slot ?? 0) - (b.slot ?? 0));
  // “全部播放”与独立各集并存时，只在片段逐个吻合、总时长也吻合时建议跳过。
  // 不改变抓取选择或原文件，无法唯一分解的播放列表交给用户核对。
  if (!bound || incomplete || sorted.length < 3) return sorted;
  const clips = sorted.map(({ titleId }) => {
    const raw = byId.get(titleId!)?.segmentMap?.trim() ?? "";
    return /^\d{1,5}(?:\s*,\s*\d{1,5})*$/.test(raw) ? raw.split(",").map(Number) : [];
  });
  const longest = sorted.reduce((a, b) => (a.durationSeconds ?? 0) >= (b.durationSeconds ?? 0) ? a : b);
  const all = clips[sorted.indexOf(longest)];
  if (all.length < 2 || !longest.durationSeconds) return sorted;
  const parts: EpisodeTarget[] = [];
  for (let offset = 0; offset < all.length;) {
    const matches = sorted.filter((item, i) => item !== longest && item.durationSeconds && clips[i].length &&
      clips[i].every((clip, j) => all[offset + j] === clip));
    if (matches.length !== 1 || parts.includes(matches[0])) return sorted;
    parts.push(matches[0]);
    offset += clips[sorted.indexOf(matches[0])].length;
  }
  const total = parts.reduce((sum, item) => sum + (item.durationSeconds ?? 0), 0);
  if (parts.length < 2 || Math.abs(longest.durationSeconds - total) > 2) return sorted;
  const remaining = sorted.filter((t) => t !== longest && !parts.includes(t));
  return [...parts, ...remaining, longest].map((file, slot) => ({ ...file, slot, compilation: file === longest }));
}

/** 只使用后端实际发布的 MKV。按输出段序号绑定，绝不把输入长片混入。 */
export function splitEpisodeTargets(outputs: readonly { path: string; fileName: string; index: number }[]): EpisodeTarget[] {
  return outputs.map(({ path, fileName, index }) => ({ path, fileName, slot: index }))
    .sort((a, b) => a.slot - b.slot);
}

export function episodeCode(season: number, episode: number) {
  return "S" + String(season).padStart(2, "0") + "E" + String(episode).padStart(2, "0");
}

/** 集号按来源精确匹配。只在用户明确跳过花絮时紧凑编号，不拿下一条填缺集。 */
export function planEpisodes(
  catalog: EpisodeCatalog,
  targets: readonly EpisodeTarget[],
  start: number,
  overrides: ReadonlyMap<string, number | "skip">,
) {
  const index = uniqueEpisodeNumbers(catalog.episodes);
  const entries: EpisodeNfoEntry[] = [];
  const assigned = new Set<number>();
  let skipped = 0;
  const rows = targets.map((target) => {
    const override = overrides.get(target.path);
    const suggestion = target.slot === null ? null : start + target.slot - skipped;
    const episode = override ?? (target.compilation ? "skip" : suggestion);
    if (episode === "skip") {
      if (target.slot !== null) skipped++;
      return { target, episode, title: target.compilation ? tr("全部播放 · 已有独立分集") : "", error: null };
    }
    const item = episode === null ? undefined : index.get(episode);
    const title = item?.titleCn?.trim() || item?.title.trim() || "";
    const error = episode === null ? tr("请选择集号")
      : assigned.has(episode) ? tr("集号重复")
      : item === null ? tr("来源有重复集号")
      : !item ? tr("来源缺少这一集")
      : !title ? tr("缺少集名") : null;
    if (!error && item && episode !== null) {
      assigned.add(episode);
      entries.push({
        path: target.path, showTitle: catalog.showTitle, season: catalog.season, episode, title,
        plot: item.plot, aired: item.aired, runtimeMinutes: item.runtimeMinutes,
      });
    }
    return { target, episode, title, error };
  });
  const valid = Number.isSafeInteger(start) && start >= 1 && start <= 99999 &&
    Number.isSafeInteger(catalog.season) && catalog.season >= 0 && catalog.season <= 9999 &&
    !!catalog.showTitle.trim() && entries.length > 0 && entries.length <= 512 && rows.every((r) => !r.error);
  return { rows, entries, valid };
}
