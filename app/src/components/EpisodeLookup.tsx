import { tr } from "../i18n/text.ts";
import { useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { SearchBar } from "./SearchBar";
import { useVideoSearch, VideoFilters, type VideoSearch } from "./VideoSearch";
import { bangumiEpisodes, tmdbEpisodes } from "../lib/episodeMetadata";
import type { EpisodeCatalog } from "../lib/episodeMetadata";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  bgmEpisodes, bgmSearch, tmdbSettingsSet, tmdbTvDetails, tmdbTvSearch,
  tmdbTvSeason, toErrorMessage,
} from "../lib/ipc";
import type { TmdbTvSeasonSummaryDto } from "../lib/types";

interface Show {
  id: number;
  name: string;
  original: string | null;
  year: number | null;
}

function showLabel(show: Show) {
  const original = show.original && show.original !== show.name ? " · " + show.original : "";
  const year = show.year ? " (" + show.year + ")" : "";
  return show.name + original + year + " · #" + show.id;
}

interface Props {
  keyword?: string;
  search?: VideoSearch;
  disabled: boolean;
  initial?: EpisodeCatalog;
  preferredSeason?: number;
  options?: (catalog: EpisodeCatalog) => ReactNode;
  children: (catalog: EpisodeCatalog) => ReactNode;
}

/** 拆集命名和独立文件的分集资料共用。仅提交搜索或选择条目、季时联网。 */
export function EpisodeLookup({ keyword = "", search: shared, disabled, initial, preferredSeason = 1, options, children }: Props) {
  const { isWebUi } = useHostCapabilities();
  const local = useVideoSearch(initial?.showTitle ?? keyword, initial?.source, initial?.bangumiFilter);
  const search = shared ?? local;
  const { source, keyword: searchText, subjects } = search;
  const [language, setLanguage] = useState(initial?.language ?? "");
  const [key, setKey] = useState("");
  const previous = initial && { id: initial.id, name: initial.showTitle, original: null, year: null };
  const [results, setResults] = useState<Show[] | null>(previous ? [previous] : null);
  // “全部”也能命中音乐、书籍和游戏。只有动画与真人影视可用作视频集表。
  const shows = subjects ? subjects.items
    .filter((t) => t.subjectType === 2 || t.subjectType === 6)
    .map((t) => ({ id: t.id, name: t.displayName, original: t.name, year: t.year })) : results;
  const [selected, setSelected] = useState<Show | null>(previous ?? null);
  const [seasons, setSeasons] = useState<TmdbTvSeasonSummaryDto[]>(initial?.seasons ?? []);
  const [season, setSeason] = useState(initial?.season ?? preferredSeason);
  const [catalog, setCatalog] = useState<EpisodeCatalog | null>(initial ?? null);
  const [warnings, setWarnings] = useState<string[]>(subjects?.warnings ?? []);
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState<"" | "search" | "episodes">("");
  const generation = useRef(0);
  useEffect(() => () => { generation.current++; }, []);
  const tmdb = source === "TMDB";
  const missingKey = tmdb && !!error?.match(/TMDB_(?:API_KEY_MISSING|AUTH_FAILED)/);

  function reset() {
    generation.current++;
    setPending("");
    setResults(null);
    setSeason(preferredSeason);
    search.setSubjects(null);
    setSelected(null);
    setSeasons([]);
    setCatalog(null);
    setWarnings([]);
    setError(null);
    setKey("");
  }

  async function request(stage: "search" | "episodes", action: (current: () => boolean) => Promise<void>) {
    const index = ++generation.current;
    const current = () => index === generation.current;
    setPending(stage);
    setError(null);
    setWarnings([]);
    setCatalog(null);
    try {
      await action(current);
    } catch (e) {
      if (current()) setError(toErrorMessage(e));
    } finally {
      if (current()) setPending("");
    }
  }

  async function runSearch(saveKey = false) {
    const text = searchText.trim();
    if (!text || disabled || pending) return;
    search.setKeyword(searchText);
    reset();
    await request("search", async (current) => {
      if (saveKey) {
        await tmdbSettingsSet({ apiKey: key.trim() });
        if (!current()) return;
      }
      if (tmdb) {
        const dto = await tmdbTvSearch(text, null, language || null);
        if (!current()) return;
        setResults(dto.items.map((t) => ({ id: t.id, name: t.name, original: t.originalName, year: t.year })));
        setWarnings(dto.warnings);
      } else {
        const dto = await bgmSearch(text, search.filter);
        if (!current()) return;
        search.setSubjects(dto);
        setWarnings(dto.warnings);
      }
    });
  }

  async function loadSeason(show: Show, n: number, current: () => boolean, available: TmdbTvSeasonSummaryDto[], notes: string[] = []) {
    setSeason(n);
    const dto = await tmdbTvSeason(show.id, n, language || null);
    if (!current()) return;
    if (dto.tvId !== show.id || dto.seasonNumber !== n) throw new Error(tr("返回的季度与选择不符，请重试。"));
    setCatalog({ source, id: show.id, showTitle: show.name, season: n, seasons: available, language, specials: n === 0, episodes: tmdbEpisodes(dto) });
    setWarnings([...notes, ...dto.warnings]);
  }

  // 特别篇是已选作品的另一份集表。空列表或读取失败时仍可直接切换。
  function loadBangumi(show: Show, specials: boolean) {
    const n = specials ? 0 : preferredSeason || 1;
    setSeason(n);
    void request("episodes", async (current) => {
      const dto = await bgmEpisodes(show.id, specials);
      if (!current()) return;
      if (dto.subjectId !== show.id) throw new Error(tr("返回的作品与选择不符，请重试。"));
      setCatalog({ source, id: show.id, showTitle: show.name, season: n, specials,
        bangumiFilter: search.filter, episodes: bangumiEpisodes(dto, specials) });
      setWarnings(dto.warnings);
    });
  }

  function selectShow(show: Show) {
    setSelected(show);
    setSeasons([]);
    if (!tmdb) return loadBangumi(show, season === 0);
    setSeason(preferredSeason);
    void request("episodes", async (current) => {
      const dto = await tmdbTvDetails(show.id, language || null);
      if (!current()) return;
      if (dto.id !== show.id) throw new Error(tr("返回的剧集与选择不符，请重试。"));
      const available = dto.seasons;
      setSeasons(available);
      const first = available.find((s) => s.seasonNumber === preferredSeason) ??
        available.find((s) => s.seasonNumber > 0) ?? available[0];
      if (!first || (preferredSeason === 0 && first.seasonNumber !== 0)) {
        throw new Error(preferredSeason === 0 ? tr("这部剧没有特别篇，可改选其他季。") : tr("没有找到可用的季，请核对作品。"));
      }
      await loadSeason(show, first.seasonNumber, current, available, dto.warnings);
    });
  }

  const seasonListed = seasons.some((s) => s.seasonNumber === season);
  return (
    <div className="episode-lookup">
      <SearchBar label={tr("作品名")} placeholder={tmdb ? tr("搜索剧集名称") : tr("搜索作品名")}
        value={searchText} onChange={(text) => { reset(); search.setKeyword(text); }}
        disabled={disabled} busy={!!pending} onSearch={() => void runSearch()}>
        <VideoFilters episodes search={search} disabled={disabled} onReset={reset} />
        {tmdb && (
          <select aria-label={tr("分集语言")} value={language} disabled={disabled}
            onChange={(e) => { reset(); setLanguage(e.target.value); }}>
            <option value="">{tr("默认语言")}</option><option value="zh-CN">{tr("简体中文")}</option>
            <option value="zh-TW">{tr("繁體中文")}</option><option value="ja">{tr("日本語")}</option>
            <option value="en-US">English</option>
          </select>
        )}
      </SearchBar>
      {shows?.length === 0 && <div role="status" className="muted">
        {subjects?.items.length ? tr("结果中没有动画或真人影视，无法匹配分集。") : tr("没有匹配的作品。试试原名或去掉卷号。")}
      </div>}
      {shows && shows.length > 0 && (
        <div className="episode-row episode-pick">
          <label className="episode-show">
            {tr("作品")}
            <select value={selected?.id ?? ""} title={selected ? showLabel(selected) : undefined} disabled={disabled}
              onChange={(e) => {
                const show = shows.find((item) => item.id === Number(e.target.value));
                if (show) selectShow(show);
              }}>
              <option value="" disabled>{tr("选择作品（{0}）", shows.length)}</option>
              {shows.map((s) => <option key={s.id} value={s.id}>{showLabel(s)}</option>)}
            </select>
          </label>
          {!tmdb && selected && (
            <select aria-label={tr("分集类型")} value={season === 0 ? "specials" : "regular"} disabled={disabled}
              onChange={(e) => loadBangumi(selected, e.target.value === "specials")}>
              <option value="regular">{tr("正片")}</option>
              <option value="specials">{tr("特别篇")}</option>
            </select>
          )}
          {tmdb && selected && seasons.length > 0 && (
            <select aria-label={tr("选择季度")} value={seasonListed ? season : ""} disabled={disabled}
              onChange={(e) => {
                const n = Number(e.target.value);
                void request("episodes", (current) => loadSeason(selected, n, current, seasons));
              }}>
              {!seasonListed && <option value="" disabled>{tr("选择季度")}</option>}
              {seasons.map((s) => (
                <option value={s.seasonNumber} key={s.seasonNumber}>
                  {tr("{0} · {1} 集", s.seasonNumber === 0 ? tr("特别篇") : tr("第 {0} 季", s.seasonNumber), s.episodeCount)}
                </option>
              ))}
            </select>
          )}
          {catalog && catalog.episodes.length > 0 && options?.(catalog)}
        </div>
      )}
      {pending && <span role="status" className={pending === "search" ? "visually-hidden" : "muted"}>
        {pending === "search" ? tr("正在搜索…") : tr("正在读取分集…")}
      </span>}
      {missingKey && !isWebUi ? (
        <form className="episode-row" onSubmit={(e) => { e.preventDefault(); void runSearch(true); }}>
          <span>{tr("请先设置可用的 TMDB 密钥，或使用 Bangumi。")}</span>
          <input type="password" autoComplete="off" aria-label="TMDB API Key" placeholder={tr("API Key 或访问令牌")}
            value={key} onChange={(e) => setKey(e.target.value)} disabled={disabled} />
          <button type="submit" className="btn small" disabled={disabled || !key.trim()}>{tr("在本机保存并搜索")}</button>
        </form>
      ) : error && <span role="alert" className="hint-line">{error}</span>}
      {warnings.length > 0 && <span className="hint-line">{warnings.join(" · ")}</span>}
      {catalog && (catalog.episodes.length > 0 ? children(catalog) :
        <span className="muted">{tr("没有可用的集号，请核对作品或更换来源。")}</span>)}
      <small className="episode-credit">{tmdb ? tr("本产品使用 TMDB API，但未获 TMDB 认可或认证") : tr("资料来自 Bangumi (bgm.tv)")}</small>
    </div>
  );
}
