import { tr } from "../i18n/text.ts";
import { useId, useRef, useState, type ReactNode } from "react";
import { SegmentedControl } from "./SegmentedControl";
import { DisclosureBody } from "./DisclosureBody";
import { episodeCode, planEpisodes } from "../lib/episodeMetadata";
import type { EpisodeCatalog, EpisodeTarget } from "../lib/episodeMetadata";
import { episodeWriteNfos, toErrorMessage } from "../lib/ipc";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { BangumiScrapeCard } from "./BangumiScrapeCard";
import { TmdbScrapeCard } from "./TmdbScrapeCard";
import { EpisodeLookup } from "./EpisodeLookup";
import { useVideoSearch, type VideoSearch } from "./VideoSearch";
import "./DiscMetadata.css";

interface SeriesProps {
  disabled: boolean;
  files: EpisodeTarget[];
  start?: number;
  season?: number;
  initial?: EpisodeCatalog;
}

function EpisodeAssignments({ catalog, files, start, season, disabled, saving, setSaving }: {
  catalog: EpisodeCatalog;
  files: EpisodeTarget[];
  saving: boolean;
  setSaving: (value: boolean) => void;
  start: number;
  season: number;
  disabled: boolean;
}) {
  const { isWebUi } = useHostCapabilities();
  const [overrides, setOverrides] = useState(new Map<string, number | "skip">());
  const [saved, setSaved] = useState<string[]>([]);
  const [error, setError] = useState("");
  const working = useRef(false);
  const plan = planEpisodes({ ...catalog, season }, files, start, overrides);
  const locked = disabled || saving;
  const numbers = [...new Set(catalog.episodes.map((t) => t.episodeNumber))].sort((a, b) => a - b);

  async function save() {
    if (isWebUi || locked || working.current || !plan.valid) return;
    working.current = true;
    setSaving(true);
    setError("");
    try {
      setSaved(await episodeWriteNfos(plan.entries));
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
        {plan.rows.map(({ target, episode, error: issue, title }) => (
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
            <span className={issue ? "episode-issue" : ""}>{issue ?? title}</span>
          </div>
        ))}
      </div>
      {error && <span className="hint-line" role="alert">{error}</span>}
      {saved.length ? (
        <span role="status" title={saved.join("\n")}>{tr("已在视频旁写入 {0} 份分集 NFO。", saved.length)}</span>
      ) : isWebUi ? (
        <span className="muted">{tr("请在桌面端写入分集 NFO。")}</span>
      ) : (
        <div className="episode-confirm">
          <button type="button" className="btn primary small" disabled={locked || !plan.valid}
            onClick={() => void save()}>{saving ? tr("正在写入…") : tr("写入 {0} 集资料", plan.entries.length)}</button>
        </div>
      )}
    </>
  );
}

function SeriesMetadata({ disabled, files, start = 1, season = 1, initial, search }: SeriesProps & { search: VideoSearch }) {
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
            catalog={catalog} files={files} saving={search.saving} setSaving={search.setSaving}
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
        {tr("可调整集号或跳过花絮。只新增同名 NFO，保留原视频和已有资料。")}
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
  keyword: string;
  disabled: boolean;
  targets: EpisodeTarget[];
  onSplit: (path: string) => void;
}

/** 写入范围只决定如何使用资料。来源和检索词独立于范围，文件操作留在对应的视频行。 */
export function DiscMetadata({ targets, keyword, disabled, onSplit }: Props) {
  const single = targets.length === 1;
  const [scope, setScope] = useState<(typeof SCOPES)[number]["value"]>(single ? "whole" : "episodes");
  const search = useVideoSearch(keyword, single ? "TMDB" : "Bangumi");
  const episodes = scope === "episodes";
  const video = { search, disabled, applyTargets: targets };
  return (
    <MetadataGroup title={tr("匹配资料")} series={episodes}
      controls={<SegmentedControl underline label={tr("资料写入范围")} options={SCOPES} value={scope}
        disabled={disabled || search.saving} onChange={setScope} />}>
      {episodes && single && (
        <div className="episode-row episode-split-hint">
          <span>{tr("一个文件包含多集？先拆分，再给每集匹配资料。")}</span>
          <button type="button" className="btn small ghost" disabled={disabled || search.saving}
            onClick={() => onSplit(targets[0].path)}>{tr("无损拆分")}</button>
        </div>
      )}
      {episodes ? <SeriesMetadata search={search} files={targets} disabled={disabled} />
        : search.source === "TMDB" ? <TmdbScrapeCard {...video} />
        : <BangumiScrapeCard {...video} mode="video" />}
    </MetadataGroup>
  );
}
