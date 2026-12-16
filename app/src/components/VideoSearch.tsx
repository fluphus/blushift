import { tr } from "../i18n/text.ts";
import { useState } from "react";
import type { EpisodeCatalog } from "../lib/episodeMetadata";
import type { BgmSearchDto, BgmTypeFilter } from "../lib/types";

/** 同一批视频共享关键词和 Bangumi 作品列表。TMDB 的电影与剧集走不同接口，结果只留在各自面板。 */
export function useVideoSearch(prefill: string, defaultSource: EpisodeCatalog["source"] = "Bangumi", defaultFilter: BgmTypeFilter = "anime") {
  const [source, setSource] = useState(defaultSource);
  const [saving, setSaving] = useState(false);
  const [draft, setKeyword] = useState<string>();
  const [filter, setFilter] = useState(defaultFilter);
  const [subjects, setSubjects] = useState<BgmSearchDto | null>(null);
  return { source, setSource, filter, setFilter, subjects, setSubjects, saving, setSaving, keyword: draft ?? prefill, setKeyword };
}

export type VideoSearch = ReturnType<typeof useVideoSearch>;

export function BangumiFilter({ value, onChange, disabled, music }: {
  value: BgmTypeFilter;
  onChange: (type: BgmTypeFilter) => void;
  disabled: boolean;
  music?: boolean;
}) {
  return (
    <select value={value} aria-label={tr("Bangumi 类型过滤")} disabled={disabled}
      onChange={(e) => onChange(e.target.value as BgmTypeFilter)}>
      <option value="anime">{tr("动画")}</option>
      <option value="movie">{tr("真人影视")}</option>
      {music && <option value="music">{tr("音乐")}</option>}
      <option value="all">{tr("全部")}</option>
    </select>
  );
}

export function VideoFilters({ search, disabled, episodes, onReset }: {
  search: VideoSearch;
  disabled: boolean;
  episodes?: boolean;
  onReset: () => void;
}) {
  return (
    <>
      <select aria-label={episodes ? tr("分集资料来源") : tr("整部资料来源")} value={search.source} disabled={disabled}
        onChange={(e) => {
          onReset();
          search.setSource(e.target.value === "TMDB" ? "TMDB" : "Bangumi");
        }}>
        <option value="Bangumi">Bangumi</option>
        <option value="TMDB">{episodes ? tr("TMDB · 剧集") : tr("TMDB · 电影")}</option>
      </select>
      {search.source === "Bangumi" && (
        <BangumiFilter value={search.filter} disabled={disabled}
          onChange={(type) => { onReset(); search.setFilter(type); }} />
      )}
    </>
  );
}
