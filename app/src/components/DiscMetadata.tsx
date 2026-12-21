import { tr } from "../i18n/text.ts";
import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import { SegmentedControl } from "./SegmentedControl";
import { DisclosureBody } from "./DisclosureBody";
import { episodeCode, episodeGroups, planEpisodes } from "../lib/episodeMetadata";
import type { AssignmentCatalog, EpisodeCatalog, EpisodeTarget } from "../lib/episodeMetadata";
import { captureHistoryWriteNfos, episodeWriteNfos, toErrorMessage } from "../lib/ipc";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { BangumiScrapeCard } from "./BangumiScrapeCard";
import { TmdbScrapeCard } from "./TmdbScrapeCard";
import { EpisodeLookup } from "./EpisodeLookup";
import { useVideoSearch, type VideoSearch } from "./VideoSearch";
import "./DiscMetadata.css";

interface SeriesProps {
  jobId?: string;
  disabled: boolean;
  files: EpisodeTarget[];
  start?: number;
  season?: number;
  initial?: EpisodeCatalog;
}

function EpisodeTitle({ name, label, disabled, changed, onCommit }: {
  name: string;
  label: string;
  disabled: boolean;
  changed: boolean;
  onCommit: (value: string | null) => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const discarded = useRef(false);
  if (draft !== null) {
    return <input type="text" className="episode-title-input" aria-label={label} value={draft}
      autoFocus maxLength={1024} disabled={disabled}
      onFocus={(event) => event.currentTarget.select()}
      onChange={(event) => setDraft(event.target.value)}
      onBlur={() => {
        if (!discarded.current) onCommit(draft.trim());
        setDraft(null);
      }}
      onKeyDown={(event) => {
        if (event.nativeEvent.isComposing || !["Escape", "Enter"].includes(event.key)) return;
        event.preventDefault();
        event.stopPropagation();
        discarded.current = event.key === "Escape";
        event.currentTarget.blur();
      }} />;
  }
  return (
    <span className="episode-title">
      <button type="button" className="episode-title-edit" disabled={disabled}
        aria-label={label} title={name || tr("填写集名")} onClick={() => {
          discarded.current = false;
          setDraft(name);
        }}>{name || tr("填写集名")}</button>
      {changed && !disabled && <button type="button" className="btn ghost small"
        onClick={() => onCommit(null)}>{tr("还原")}</button>}
    </span>
  );
}

function EpisodeAssignments({ catalog, files, start, season, disabled, saving, setSaving, jobId }: {
  jobId?: string;
  catalog: AssignmentCatalog;
  files: EpisodeTarget[];
  saving: boolean;
  setSaving: (value: boolean) => void;
  start: number;
  season: number;
  disabled: boolean;
}) {
  const { isWebUi, can } = useHostCapabilities();
  const useReceipt = !!jobId && can("capture_history_write_nfos") && can("capture_history_check");
  const writable = !isWebUi || useReceipt;
  const [corrected, setCorrected] = useState(new Map<number, string>());
  const [overrides, setOverrides] = useState(new Map<string, number | "skip">());
  const [saved, setSaved] = useState<string[]>([]);
  const [error, setError] = useState("");
  const working = useRef(false);
  const plan = planEpisodes({ ...catalog, season }, files, start, overrides, corrected);
  const locked = disabled || saving;
  const numbers = [...new Set(catalog.episodes.map((t) => t.episodeNumber))].sort((a, b) => a - b);

  async function save() {
    if (!writable || locked || working.current || !plan.valid) return;
    working.current = true;
    setSaving(true);
    setError("");
    try {
      setSaved(useReceipt && jobId
        ? await captureHistoryWriteNfos(jobId, plan.entries)
        : await episodeWriteNfos(plan.entries));
    } catch (reason) {
      setError(toErrorMessage(reason));
    } finally {
      working.current = false;
      setSaving(false);
    }
  }

  return (
    <>
      <div className="episode-list" aria-label={tr("分集对应关系")}>
        <div className="episode-columns" aria-hidden="true">
          <span>{tr("文件名")}</span><span>{tr("集号")}</span><span>{tr("匹配标题")}</span>
        </div>
        {plan.rows.map(({ target, episode, error: issue, title, editable, original }) => (
          <div className="episode-match" key={target.path}>
            <span title={target.path}>
              {target.titleId != null && <span className="muted">#{target.titleId} · </span>}
              {target.fileName}
            </span>
            <select aria-label={target.fileName + tr(" 的集号")} value={episode ?? ""} disabled={locked || !!saved.length}
              onChange={(e) => {
                const text = e.target.value;
                const next = new Map(overrides);
                if (text === "auto") next.delete(target.path);
                else next.set(target.path, text === "skip" ? "skip" : Number(text));
                setOverrides(next);
                setError("");
              }}>
              {episode === null && <option value="" disabled>{tr("选择集号")}</option>}
              <option value="skip">{tr("跳过")}</option>
              {overrides.has(target.path) && target.slot !== null && <option value="auto">{tr("恢复顺序")}</option>}
              {typeof episode === "number" && !numbers.includes(episode) &&
                <option value={episode} disabled>{episodeCode(season, episode)}</option>}
              {numbers.map((n) => <option key={n} value={n}>{episodeCode(season, n)}</option>)}
            </select>
            {writable && editable && typeof episode === "number" && (!issue || !title) ? (
              <EpisodeTitle key={episode} name={title} label={tr("编辑 {0} 的集名", episodeCode(season, episode))}
                disabled={locked || !!saved.length} changed={corrected.has(episode)}
                onCommit={(value) => {
                  const next = new Map(corrected);
                  if (value === null || value === original) next.delete(episode);
                  else next.set(episode, value);
                  setCorrected(next);
                  setError("");
                }} />
            ) : <span className={issue ? "episode-issue" : ""}>{issue ?? title}</span>}
          </div>
        ))}
      </div>
      {error && <span className="hint-line" role="alert">{error}</span>}
      {saved.length ? (
        <span role="status" title={saved.join("\n")}>{tr("已在视频旁写入 {0} 份分集 NFO。", saved.length)}</span>
      ) : !writable ? (
        <span className="muted">{jobId
          ? tr("当前连接无法写入分集 NFO。")
          : tr("WebUI 仅允许为抓取记录中的视频写入分集 NFO。")}</span>
      ) : (
        <div className="episode-confirm">
          <button type="button" className="btn primary small" disabled={locked || !plan.valid}
            onClick={() => void save()}>{saving ? tr("正在写入…") : tr("写入 {0} 集资料", plan.entries.length)}</button>
        </div>
      )}
    </>
  );
}

function SeriesMetadata({ disabled, files, start = 1, season = 1, initial, search, jobId }: SeriesProps & { search: VideoSearch }) {
  const [regularStart, setRegularStart] = useState(String(season === 0 ? 1 : start));
  const [specialStart, setSpecialStart] = useState(String(season === 0 ? start : 1));
  const [seasonText, setSeasonText] = useState(String(season || 1));
  const locked = disabled || search.saving;
  return (
    <EpisodeLookup search={search} disabled={locked} initial={initial} preferredSeason={season}
      options={(catalog) => (
        <>
          {catalog.source === "Bangumi" && !catalog.specials && (
            <label title={tr("Bangumi 按作品收录，请选对应季度的条目，再指定资料中的季号。")}>
              {tr("季号")}
              <input type="number" min={1} max={9999} disabled={locked} value={seasonText}
                onChange={(e) => setSeasonText(e.target.value)} />
            </label>
          )}
          <label>{tr("起始集号")}
            <input type="number" min={1} max={99999} disabled={locked}
              value={catalog.specials ? specialStart : regularStart}
              onChange={(e) => (catalog.specials ? setSpecialStart : setRegularStart)(e.target.value)} />
          </label>
        </>
      )}>
      {(catalog) => {
        const first = Number(catalog.specials ? specialStart : regularStart);
        const n = catalog.source === "TMDB" || catalog.specials ? catalog.season : Number(seasonText);
        if (!Number.isSafeInteger(n) || n < (catalog.specials ? 0 : 1) || n > 9999) {
          return <span role="alert">{tr("季号请填 1 到 9999 的整数。特别篇请在作品旁选择。")}</span>;
        }
        if (!Number.isSafeInteger(first) || first < 1 || first > 99999) {
          return <span role="alert">{tr("起始集号请填 1 到 99999 的整数。")}</span>;
        }
        return (
          <EpisodeAssignments key={JSON.stringify([catalog.source, catalog.id, n, first])}
            catalog={catalog} files={files} jobId={jobId} saving={search.saving} setSaving={search.setSaving}
            start={first} season={n} disabled={locked} />
        );
      }}
    </EpisodeLookup>
  );
}

function MetadataGroup({ title, controls, series, split, initial, children }: {
  title: string;
  controls?: ReactNode;
  series: boolean;
  split?: boolean;
  initial?: string;
  children: ReactNode;
}) {
  const id = useId();
  const [open, setOpen] = useState(!!initial);
  return (
    <section className={split ? "disc-metadata split-metadata" : "disc-metadata"} aria-label={title}>
      <div className="metadata-surface">
        <header className="metadata-head">
          <button type="button" className="metadata-toggle" aria-expanded={open} aria-controls={id}
            onClick={() => setOpen(!open)}>
            <svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor"
              strokeWidth="1.65" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <path d="m5 2.7 4.3 4.3L5 11.3" />
            </svg>
            {title}
          </button>
          {open ? controls
            : <span className="muted">{initial || "Bangumi · TMDB"}</span>}
        </header>
        <DisclosureBody id={id} open={open} keepMounted>
          <div className="metadata-fields">{children}</div>
        </DisclosureBody>
      </div>
      {open && series && <p className="metadata-footnote">
        {tr("可改集号、点击集名纠错或跳过花絮。只新增同名 NFO，保留原视频和已有资料。")}
      </p>}
    </section>
  );
}

/** 拆分结果直接关联该次已发布的文件，原片与其他批次不会混入。 */
export function SplitEpisodeMetadata({ keyword, ...props }: SeriesProps & { keyword: string }) {
  const search = useVideoSearch(props.initial?.showTitle ?? keyword, props.initial?.source, props.initial?.bangumiFilter);
  return (
    <MetadataGroup title={tr("为 {0} 个文件匹配分集资料", props.files.length)} split series initial={props.initial?.showTitle}>
      <SeriesMetadata {...props} search={search} />
    </MetadataGroup>
  );
}

const SCOPES = [
  { value: "episodes", get label() { return tr("分集"); } },
  { value: "whole", get label() { return tr("整部"); } },
] as const;

interface Props {
  jobId?: string;
  keyword: string;
  catalogName?: string;
  disabled: boolean;
  targets: EpisodeTarget[];
  onSplit: (path: string) => void;
}

function SeasonAssignments({ group, shared, separate, jobId, disabled, active }: {
  group: ReturnType<typeof episodeGroups>[number];
  shared: VideoSearch;
  separate: boolean;
  jobId?: string;
  disabled: boolean;
  active: boolean;
}) {
  const { files, series } = group;
  const local = series?.catalog;
  const [online, setOnline] = useState(false);
  const [visited, setVisited] = useState(active);
  useEffect(() => { if (active) setVisited(true); }, [active]);
  // Mixed discs keep independent regular/special results and corrections.
  const own = useVideoSearch(shared.keyword, shared.source, shared.filter);
  const search = separate ? { ...own, saving: shared.saving, setSaving: shared.setSaving } : shared;
  if (!active && !visited) return null;
  return (
    <div className="metadata-season" hidden={!active}>
      {local && <div className="episode-row">
        <span>{local.showTitle} · TheDiscDB</span>
        <button type="button" className="btn small ghost" disabled={disabled || search.saving}
          onClick={() => setOnline(!online)}>{online ? tr("使用盘表") : tr("搜索其他资料")}</button>
      </div>}
      {local && series && <div className="metadata-season" hidden={online}>
        <EpisodeAssignments catalog={local} files={files} jobId={jobId} saving={search.saving} setSaving={search.setSaving}
          start={series.start} season={local.season} disabled={disabled} />
      </div>}
      {(!local || online) && <SeriesMetadata search={search} files={files} jobId={jobId} disabled={disabled}
        season={series?.season} start={series?.start} />}
    </div>
  );
}

/** 写入范围只决定如何使用资料。来源和检索词独立于范围，文件操作留在对应的视频行。 */
export function DiscMetadata({ targets, keyword, catalogName, disabled, onSplit, jobId }: Props) {
  const single = targets.length === 1;
  const groups = episodeGroups(targets, catalogName ?? "");
  const [selected, setSelected] = useState<number>();
  const season = groups.find((g) => g.series?.season === selected)?.series?.season ?? groups[0].series?.season;
  const defaultWhole = single && !groups[0].series && !targets[0].compilation;
  const [scope, setScope] = useState<(typeof SCOPES)[number]["value"]>(defaultWhole ? "whole" : "episodes");
  const search = useVideoSearch(keyword, defaultWhole ? "TMDB" : "Bangumi");
  const episodes = scope === "episodes";
  const video = { search, disabled, applyTargets: targets };
  return (
    <MetadataGroup title={tr("匹配资料")} series={episodes}
      controls={<SegmentedControl underline label={tr("资料写入范围")} options={SCOPES} value={scope}
        disabled={disabled || search.saving} onChange={setScope} />}>
      {episodes && single && !groups[0].series && (
        <div className="episode-row episode-split-hint">
          <span>{tr("一个文件包含多集？先拆分，再给每集匹配资料。")}</span>
          <button type="button" className="btn small ghost" disabled={disabled || search.saving}
            onClick={() => onSplit(targets[0].path)}>{tr("无损拆分")}</button>
        </div>
      )}
      {episodes && groups.length > 1 && (
        <div className="episode-row">
          <select value={season} aria-label={tr("盘内分集")} disabled={disabled || search.saving}
            onChange={(event) => setSelected(Number(event.target.value))}>
            {groups.map(({ series, files }) => (
              <option key={series?.season} value={series?.season}>
                {series?.season === 0 ? tr("特别篇") : tr("第 {0} 季", series?.season ?? 1)} · {files.length}
              </option>
            ))}
          </select>
        </div>
      )}
      {episodes && groups.map((group) => <SeasonAssignments key={group.series?.season ?? "unknown"} group={group}
        shared={search} separate={groups.length > 1} jobId={jobId} disabled={disabled}
        active={season === group.series?.season} />)}
      {!episodes && (search.source === "TMDB" ? <TmdbScrapeCard {...video} />
        : <BangumiScrapeCard {...video} mode="video" />)}
    </MetadataGroup>
  );
}
