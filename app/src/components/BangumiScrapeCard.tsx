/**
 * R108：Bangumi（bgm.tv）单源刮削卡（BD/DVD 影视 + CD 音乐，可复用）。
 *
 * 行为边界：
 * - **只在用户点击「搜索 / 选中条目 / 应用」时联网**：进入页面不请求、不后台轮询、
 *   不自动批量、不镜像数据库；
 * - 搜索框 + 类型过滤（全部/动画/真人影视/音乐）；`keywordPrefill` 只**预填**不自动搜索；
 * - 结果列表与详情都显示封面预览：后端有界下载后返回 `dataUrl`（WebView CSP 的
 *   `img-src` 不含远程 https，不能直接 `<img src="https://lain.bgm.tv/…">`）；
 * - 用户选中条目 → `bgm_subject` 拉详情（音乐含曲目表）；「应用」才写盘/填表：
 *   - video（BD/DVD）：`<stem>.nfo`（Kodi XML）+ `<stem>.bangumi.json` +
 *     `<stem>-poster.jpg`（仅用户应用时下载封面；**不重新封装 MKV**）；
 *   - music（CD）：只缓存封面并回调父组件填表单（专辑/艺术家/日期/封面路径），
 *     曲目表若 Bangumi 无则提示手动；
 * - 来源徽标 + `数据来源：Bangumi (bgm.tv)`；失败不阻断抓取/播放，错误可复制。
 */

import { labels, tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ReactElement } from "react";
import { SearchBar } from "./SearchBar";
import { BangumiFilter, VideoFilters, type VideoSearch } from "./VideoSearch";

import { copyText } from "../lib/clipboard";
import { bgmSearch, bgmSubject, bgmWriteSidecar, toErrorMessage } from "../lib/ipc";
import type {
  BgmCoverDto,
  BgmSearchDto,
  BgmSidecarDto,
  BgmSubjectDto,
  BgmSubjectReportDto,
  BgmTypeFilter,
} from "../lib/types";
import { ErrorNote } from "./ErrorNote";

/** 视频模式可选的输出文件（来自 BD/DVD 抓取结果）。 */
export interface BangumiApplyTarget {
  path: string;
  fileName: string;
}

/** 音乐模式应用成功后交给父组件（填表单/封面路径）。 */
export interface BangumiApplyResult {
  report: BgmSubjectReportDto;
  sidecar: BgmSidecarDto;
}

export interface BangumiScrapeCardProps {
  /** `video` = BD/DVD（写 sidecar）；`music` = CD（填表单，只缓存封面）。 */
  mode: "video" | "music";
  search?: VideoSearch;
  /** 预填关键词（视频=探测标题/光盘名；音乐=专辑/艺术家）；只预填，不自动搜索。 */
  keywordPrefill?: string | null;
  /** 预填来源说明（显示在输入框下方）。 */
  prefillHint?: string | null;
  /** 整卡禁用（如尚未探测/没有输出文件）。 */
  disabled?: boolean;
  /** 禁用原因（显示给用户）。 */
  disabledReason?: string | null;
  /** video：可应用的输出文件列表（为空时应用按钮禁用）。 */
  applyTargets?: BangumiApplyTarget[];
  /** music：应用成功回调（父组件负责覆盖确认/曲线填表）。 */
  onMusicApply?: (result: BangumiApplyResult) => void;
  /** music：父组件处理中（避免重复应用）。 */
  applyBusy?: boolean;
  /** 卡片标题（默认按模式生成）。 */
  title?: string;
}

/** 复制按钮（路径/错误原文；与其它面板风格一致）。 */
function CopyButton({ text, label }: { text: string; label: string }) {
  const [status, setStatus] = useState<"idle" | "ok" | "fail">("idle");
  const timerRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    },
    [],
  );
  return (
    <button
      type="button"
      className="btn small ghost"
      aria-label={tr("复制{0}", label)}
      title={tr("复制{0}", label)}
      onClick={() => {
        void copyText(text).then((ok) => {
          setStatus(ok ? "ok" : "fail");
          if (timerRef.current !== null) window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => setStatus("idle"), 1500);
        });
      }}
    >
      {status === "ok" ? tr("已复制") : status === "fail" ? tr("复制失败") : tr("复制")}
    </button>
  );
}

function coverImage(cover: BgmCoverDto | null, alt: string, className: string): ReactElement | null {
  if (cover !== null && cover.status === "fetched" && cover.dataUrl !== null) {
    return <img className={className} src={cover.dataUrl} alt={alt} width={120} height={120} />;
  }
  return null;
}

function coverStatusLabel(cover: BgmCoverDto | null): string {
  if (cover === null) return tr("未加载");
  switch (cover.status) {
    case "fetched":
      return tr("已加载");
    case "noCover":
      return tr("无封面");
    case "failed":
      return tr("加载失败");
    case "skipped":
      return tr("未加载");
    case "notRequested":
      return tr("未请求");
    default:
      return cover.status;
  }
}

const SUBJECT_TYPES: Readonly<Record<number, string>> = labels({
  1: "书籍", 2: "动画", 3: "音乐", 4: "游戏", 6: "真人影视",
});

/** 结果行/详情共用的来源/类型/评分徽标。 */
function SubjectBadges({ subject }: { subject: BgmSubjectDto }) {
  return (
    <span className="bgm-badges">
      <span className="badge neutral">{SUBJECT_TYPES[subject.subjectType] ?? tr("未知")}</span>
      {subject.nsfw && <span className="badge warn">R18</span>}
      {subject.score !== null && (
        <span className="badge ok">{tr("评分 {0}", subject.score.toFixed(1))}</span>
      )}
      {subject.rank !== null && subject.rank > 0 && (
        <span className="badge neutral">Rank #{subject.rank}</span>
      )}
      {subject.date !== null && <span className="badge neutral">{subject.date}</span>}
      {subject.platform !== null && <span className="badge neutral">{subject.platform}</span>}
    </span>
  );
}

// Bangumi supplies these literal keys. Only the labels are translated. The API keys
// determine order and identity, and values (including titles) always stay verbatim.
const VIDEO_FIELDS = labels({
  上映日: "上映日",
  片长: "片长",
  类型: "类型",
  "国家/地区": "国家/地区",
  语言: "语言",
  imdb_id: "IMDb",
  导演: "导演",
  编剧: "编剧",
  主演: "主演",
  制作: "制作",
  出品: "出品",
});
const MUSIC_FIELDS = labels({
  艺术家: "艺术家",
  发售日期: "发售日期",
  发行方: "发行方",
  录音: "录音",
  番号: "番号",
  碟片数量: "碟片数量",
  播放时长: "播放时长",
  版本特性: "版本特性",
  作曲: "作曲",
  编曲: "编曲",
});

function priorityInfobox(subject: BgmSubjectDto, fields: Readonly<Record<string, string>>) {
  const selected: Array<{ key: string; label: string; value: string }> = [];
  for (const [key, label] of Object.entries(fields)) {
    const entry = subject.infobox.find((item) => item.key === key);
    if (entry?.value.trim()) selected.push({ key, label, value: entry.value });
  }
  return selected;
}

export function BangumiScrapeCard({
  mode,
  search,
  keywordPrefill = null,
  prefillHint = null,
  disabled = false,
  disabledReason = null,
  applyTargets = [],
  onMusicApply,
  applyBusy = false,
  title,
}: BangumiScrapeCardProps) {
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const [localKeyword, setLocalKeyword] = useState("");
  const [localFilter, setLocalFilter] = useState<BgmTypeFilter>(mode === "music" ? "music" : "anime");
  const keyword = search?.keyword ?? localKeyword;
  const typeFilter = search?.filter ?? localFilter;
  const [searchBusy, setSearchBusy] = useState(false);
  const [searchError, setSearchError] = useState<string | null>(null);
  const [localResults, setLocalResults] = useState<BgmSearchDto | null>(null);
  const searchResult = search ? search.subjects : localResults;
  const setSearchResult = search?.setSubjects ?? setLocalResults;
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [detailBusy, setDetailBusy] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [detail, setDetail] = useState<BgmSubjectReportDto | null>(null);
  const [writeCover, setWriteCover] = useState(true);
  const [localSaving, setLocalSaving] = useState(false);
  const applyBusyInternal = search?.saving ?? localSaving;
  const setApplyBusyInternal = search?.setSaving ?? setLocalSaving;
  const [applyError, setApplyError] = useState<string | null>(null);
  const [applyResult, setApplyResult] = useState<BgmSidecarDto | null>(null);
  const [targetPath, setTargetPath] = useState<string>("");
  const searchSeqRef = useRef(0);
  const detailSeqRef = useRef(0);
  const lastPrefillRef = useRef<string | null>(null);

  // 预填关键词：只填空输入或「上次预填未改」的输入，绝不自动搜索。
  useEffect(() => {
    const next = (keywordPrefill ?? "").trim();
    if (next === "") return;
    setLocalKeyword((current) => {
      if (current.trim() === "" || current === lastPrefillRef.current) {
        lastPrefillRef.current = next;
        return next;
      }
      return current;
    });
  }, [keywordPrefill]);

  // 只有一个输出时直接选中，多个文件需要明确指定。
  useEffect(() => {
    if (applyTargets.length === 0) {
      setTargetPath("");
      return;
    }
    setTargetPath((current) =>
      applyTargets.some((target) => target.path === current) ? current : applyTargets.length === 1 ? applyTargets[0].path : "",
    );
  }, [applyTargets]);

  const busy = disabled || searchBusy || detailBusy || applyBusyInternal || applyBusy;
  const titleText =
    title ?? (mode === "video" ? tr("Bangumi 影视") : tr("Bangumi 音乐"));

  const resetSelection = useCallback(() => {
    detailSeqRef.current += 1;
    setSelectedId(null);
    setDetail(null);
    setDetailError(null);
    setDetailBusy(false);
    setApplyError(null);
    setApplyResult(null);
  }, []);

  const runSearch = useCallback(async () => {
    const trimmed = keyword.trim();
    if (disabled) return;
    if (trimmed === "") {
      setSearchError(tr("[BGM_INVALID_KEYWORD] 请输入搜索关键词。"));
      return;
    }
    search?.setKeyword(keyword);
    const seq = (searchSeqRef.current += 1);
    setSearchBusy(true);
    setSearchError(null);
    resetSelection();
    setSearchResult(null);
    try {
      const result = await bgmSearch(trimmed, typeFilter);
      if (!mountedRef.current || seq !== searchSeqRef.current) return;
      setSearchResult(result);
    } catch (error) {
      if (!mountedRef.current || seq !== searchSeqRef.current) return;
      setSearchError(toErrorMessage(error));
    } finally {
      if (mountedRef.current && seq === searchSeqRef.current) setSearchBusy(false);
    }
  }, [disabled, keyword, resetSelection, search?.setKeyword, setSearchResult, typeFilter]);

  const selectSubject = useCallback(
    async (id: number) => {
      if (disabled) return;
      const seq = (detailSeqRef.current += 1);
      setSelectedId(id);
      setDetail(null);
      setDetailError(null);
      setDetailBusy(true);
      setApplyError(null);
      setApplyResult(null);
      try {
        const report = await bgmSubject(id);
        if (!mountedRef.current || seq !== detailSeqRef.current) return;
        setDetail(report);
      } catch (error) {
        if (!mountedRef.current || seq !== detailSeqRef.current) return;
        setDetailError(toErrorMessage(error));
      } finally {
        if (mountedRef.current && seq === detailSeqRef.current) setDetailBusy(false);
      }
    },
    [disabled],
  );

  const apply = useCallback(async () => {
    if (detail === null || disabled) return;
    if (mode === "video" && targetPath.trim() === "") {
      setApplyError(
        tr("[BGM_INVALID_OUTPUT_PATH] 请选择要写入的输出文件。"),
      );
      return;
    }
    setApplyBusyInternal(true);
    setApplyError(null);
    setApplyResult(null);
    try {
      const sidecar = await bgmWriteSidecar(
        mode === "video" ? targetPath.trim() : "",
        detail.subject.id,
        writeCover,
        mode === "video" ? "video" : "music",
      );
      if (!mountedRef.current) return;
      setApplyResult(sidecar);
      if (mode === "music" && onMusicApply !== undefined) {
        onMusicApply({ report: detail, sidecar });
      }
    } catch (error) {
      if (!mountedRef.current) return;
      setApplyError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setApplyBusyInternal(false);
    }
  }, [detail, disabled, mode, onMusicApply, setApplyBusyInternal, targetPath, writeCover]);

  const resultSummary = useMemo(() => {
    if (searchResult === null) return null;
    const count = searchResult.items.length;
    const parts = [count < searchResult.total ? tr("显示前 {0} 项，共 {1} 项", count, searchResult.total) : tr("{0} 个结果", count)];
    if (searchResult.fromCache && searchResult.cacheAgeSeconds !== null) {
      parts.push(tr("缓存结果（{0} 分钟前）", Math.max(1, Math.round(searchResult.cacheAgeSeconds / 60))));
    }
    return parts.join(" · ");
  }, [uiLanguage(), searchResult]);

  const detailInfobox = detail === null
    ? []
    : priorityInfobox(
        detail.subject,
        mode === "music" ? MUSIC_FIELDS : VIDEO_FIELDS,
      );

  function resetSearch() {
    resetSelection();
    setSearchResult(null);
    setSearchError(null);
  }

  return (
    <section className={search ? "bgm-card" : "card bgm-card"} aria-label={titleText}>
      {!search && (
        <div className="card-head">
          <h2 className="card-title">{titleText}</h2>
        </div>
      )}

      {disabled && (
        <p className="hint-line" role="note">
          {disabledReason ?? tr("请先完成前置步骤。")}
        </p>
      )}
      {!disabled && disabledReason !== null && disabledReason !== "" && (
        <p className="hint-line" role="note">
          {disabledReason}
        </p>
      )}

      <SearchBar label={tr("Bangumi 搜索关键词")} placeholder={mode === "video" ? tr("搜索作品名") : tr("搜索专辑或艺术家")}
        value={keyword} onSearch={() => void runSearch()} disabled={busy} busy={searchBusy}
        onChange={(text) => {
          resetSearch();
          if (search) search.setKeyword(text);
          else setLocalKeyword(text);
        }}>
        {search ? <VideoFilters search={search} disabled={busy} onReset={resetSearch} />
          : <BangumiFilter music={mode === "music"} value={typeFilter} disabled={busy}
              onChange={(type) => { resetSearch(); setLocalFilter(type); }} />}
      </SearchBar>
      {prefillHint !== null && prefillHint !== "" && (
        <p className="hint-line">{prefillHint}</p>
      )}

      {searchError !== null && (
        <ErrorNote
          title={tr("Bangumi 搜索失败")}
          message={searchError}
          hint={describeBgmError(searchError)}
          onDismiss={() => setSearchError(null)}
        />
      )}

      {searchResult !== null && (
        <>
          {searchResult.warnings.length > 0 && (
            <details className="cd-diagnostics">
              <summary>{tr("搜索警告（{0}）", searchResult.warnings.length)}</summary>
              <ul className="notes">
                {searchResult.warnings.map((warning, index) => (
                  <li key={`bgm-search-warning-${index}`}>{warning}</li>
                ))}
              </ul>
            </details>
          )}
          {searchResult.items.length === 0 ? (
            <p className="muted" role="status">
              {tr("没有匹配条目，换个关键词或类型试试。")}
            </p>
          ) : (
            <fieldset className="cd-releases bgm-results">
              <legend>{resultSummary}</legend>
              {searchResult.items.map((subject) => (
                <label
                  className="cd-release bgm-result"
                  key={`bgm-${subject.id}`}
                  title={subject.subjectUrl}
                >
                  <input
                    type="radio"
                    name="bgm-search-result"
                    value={subject.id}
                    checked={selectedId === subject.id}
                    onChange={() => void selectSubject(subject.id)}
                    disabled={disabled || searchBusy || applyBusyInternal}
                  />
                  {coverImage(subject.cover, tr("{0} 封面", subject.displayName), "bgm-thumb")}
                  <span className="cd-release-body">
                    <span className="cd-release-title">
                      {subject.displayName}
                      {subject.nameCn !== null && subject.nameCn !== subject.name && (
                        <span className="muted">（{subject.name}）</span>
                      )}
                    </span>
                    <span className="cd-release-meta">
                      <SubjectBadges subject={subject} />
                    </span>
                    {subject.cover?.message && (
                      <span className="cd-release-reasons">{tr("封面 · {0}", subject.cover.message)}</span>
                    )}
                  </span>
                </label>
              ))}
            </fieldset>
          )}
        </>
      )}

      {detailBusy && <p className="muted" role="status">{tr("正在获取条目详情…")}</p>}
      {detailError !== null && (
        <ErrorNote
          title={tr("Bangumi 条目详情获取失败")}
          message={detailError}
          hint={describeBgmError(detailError)}
          onDismiss={() => setDetailError(null)}
        />
      )}

      {detail !== null && (
        <div className="bgm-detail">
          <div className="cd-cover-row">
            {coverImage(detail.subject.cover, tr("条目标题封面"), "cd-cover")}
            <div className="cd-cover-meta">
              <div>
                {tr("封面预览：")}<strong>{coverStatusLabel(detail.subject.cover)}</strong>
                {detail.subject.cover?.width !== null &&
                  detail.subject.cover?.width !== undefined &&
                  ` · ${detail.subject.cover.width}×${detail.subject.cover.height ?? "?"}`}
                {detail.subject.cover?.bytes !== null &&
                  detail.subject.cover?.bytes !== undefined &&
                  ` · ${formatBytes(detail.subject.cover.bytes)}`}
              </div>
              {detail.subject.cover?.cachePath !== null &&
                detail.subject.cover?.cachePath !== undefined && (
                  <div className="mono cd-path-line">
                    {detail.subject.cover.cachePath}
                    <CopyButton text={detail.subject.cover.cachePath} label={tr("封面缓存路径")} />
                  </div>
                )}
              {detail.subject.coverUrl !== null && (
                <div className="mono cd-path-line">
                  {detail.subject.coverUrl}
                  <CopyButton text={detail.subject.coverUrl} label={tr("封面来源 URL")} />
                </div>
              )}
              {detail.subject.cover?.message !== null &&
                detail.subject.cover?.message !== undefined && (
                  <div className="muted">{detail.subject.cover.message}</div>
                )}
            </div>
          </div>

          <h3 className="bgm-detail-title">
            {detail.subject.displayName}
            {detail.subject.nameCn !== null && detail.subject.nameCn !== detail.subject.name && (
              <span className="muted"> · {detail.subject.name}</span>
            )}
          </h3>
          <SubjectBadges subject={detail.subject} />
          <div className="mono cd-path-line">
            {detail.subject.subjectUrl}
            <CopyButton text={detail.subject.subjectUrl} label={tr("Bangumi 条目页 URL")} />
          </div>
          {detail.warnings.length > 0 && (
            <details className="cd-diagnostics" open>
              <summary>{tr("条目警告（{0}）", detail.warnings.length)}</summary>
              <ul className="notes">
                {detail.warnings.map((warning, index) => (
                  <li key={`bgm-detail-warning-${index}`}>{warning}</li>
                ))}
              </ul>
            </details>
          )}

          {detail.subject.summary !== null && (
            <p className="bgm-summary">{detail.subject.summary}</p>
          )}

          {detailInfobox.length > 0 && (
            <dl className="bgm-infobox">
              {detailInfobox.map((entry) => (
                <div key={`bgm-infobox-${entry.key}`}>
                  <dt>{entry.label}</dt>
                  <dd>{entry.value}</dd>
                </div>
              ))}
            </dl>
          )}
          {detail.subject.tags.length > 0 && (
            <p className="bgm-tags">
              {detail.subject.tags.slice(0, 20).map((tag) => (
                <span className="badge neutral" key={`bgm-tag-${tag.name}`}>
                  {tag.name}
                </span>
              ))}
            </p>
          )}
          {detail.subject.infobox.length > 0 && (
            <details className="cd-diagnostics">
              <summary>{tr("完整信息（{0} 项）", detail.subject.infobox.length)}</summary>
              <dl className="bgm-infobox">
                {detail.subject.infobox.map((entry, index) => (
                  <div key={`bgm-infobox-all-${index}-${entry.key}`}>
                    <dt>{entry.key}</dt>
                    <dd>{entry.value}</dd>
                  </div>
                ))}
              </dl>
            </details>
          )}

          {mode === "music" && (
            <div className="bgm-tracks">
              <h3 className="cd-subhead">{tr("曲目表")}</h3>
              {detail.subject.tracks.length === 0 ? (
                <p className="hint-line" role="note">
                  {tr("Bangumi 未提供曲目列表，请手动填写。")}
                </p>
              ) : (
                <div className="cd-table-wrap">
                  <table className="cd-table">
                    <caption className="cd-caption">
                      {tr("曲目（{0}）", detail.subject.tracks.length)}</caption>
                    <thead>
                      <tr>
                        <th scope="col">{tr("碟")}</th>
                        <th scope="col">{tr("曲目")}</th>
                        <th scope="col">{tr("标题")}</th>
                        <th scope="col">{tr("时长")}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {detail.subject.tracks.map((track) => (
                        <tr key={`bgm-track-${track.disc ?? 0}-${track.number}-${track.episodeId ?? "x"}`}>
                          <td>{track.disc ?? 1}</td>
                          <td>{track.number}</td>
                          <td>
                            {track.title}
                            {track.titleCn !== null && track.titleCn !== track.title && (
                              <span className="muted">（{track.titleCn}）</span>
                            )}
                          </td>
                          <td>
                            {track.durationSeconds !== null
                              ? formatDuration(track.durationSeconds)
                              : "—"}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </div>
          )}

          <div className="cd-row bgm-apply">
            {mode === "video" && (
              <label className="cd-field">
                <span className="cd-field-label">{tr("写入目标")}</span>
                <select
                  className="cd-input"
                  value={targetPath}
                  onChange={(event) => setTargetPath(event.target.value)}
                  disabled={busy}
                >
                  {applyTargets.length > 1 && <option value="" disabled>{tr("请选择正片文件")}</option>}
                  {applyTargets.length === 0 ? (
                    <option value="">{tr("（暂无抓取产物：请先完成 BD/DVD 抓取）")}</option>
                  ) : (
                    applyTargets.map((target) => (
                      <option key={target.path} value={target.path}>
                        {target.fileName} — {target.path}
                      </option>
                    ))
                  )}
                </select>
              </label>
            )}
            <label className="check-row">
              <input
                type="checkbox"
                checked={writeCover}
                onChange={(event) => setWriteCover(event.target.checked)}
                disabled={busy}
              />
              {tr("下载并写入封面")}
            </label>
            <button
              type="button"
              className={mode === "video" ? "btn primary" : "btn"}
              onClick={() => void apply()}
              disabled={
                busy ||
                (mode === "video" && targetPath.trim() === "") ||
                (mode === "video" && applyTargets.length === 0)
              }
            >
              {applyBusyInternal || applyBusy
                ? tr("应用中…")
                : mode === "video"
                  ? tr("写入 NFO 与海报")
                  : tr("填入表单")}
            </button>
          </div>

          {applyError !== null && (
            <ErrorNote
              title={tr("Bangumi 应用失败")}
              message={applyError}
              hint={describeBgmError(applyError)}
              onDismiss={() => setApplyError(null)}
            />
          )}

          {applyResult !== null && (
            <div className="bgm-written" role="status">
              <div>
                <strong>{tr("已应用")}</strong>（{applyResult.mode === "coverOnly" ? tr("已填入表单") : tr("已写入 NFO 与海报")}）
              </div>
              {applyResult.written.length > 0 && (
                <ul className="notes">
                  {applyResult.written.map((path) => (
                    <li key={`bgm-written-${path}`}>
                      <span className="mono">{path}</span> <CopyButton text={path} label={tr("写入路径")} />
                    </li>
                  ))}
                </ul>
              )}
              {applyResult.overwritten.length > 0 && (
                <div className="hint-line">
                  {tr("已覆盖文件 · {0}", applyResult.overwritten.join("；"))}
                </div>
              )}
              {applyResult.cover.cachePath !== null && (
                <div className="mono cd-path-line">
                  {tr("封面文件：")}{applyResult.cover.cachePath}
                  <CopyButton text={applyResult.cover.cachePath} label={tr("封面文件路径")} />
                </div>
              )}
              {applyResult.warnings.length > 0 && (
                <details className="cd-diagnostics" open>
                  <summary>{tr("写入警告（{0}）", applyResult.warnings.length)}</summary>
                  <ul className="notes">
                    {applyResult.warnings.map((warning, index) => (
                      <li key={`bgm-apply-warning-${index}`}>{warning}</li>
                    ))}
                  </ul>
                </details>
              )}
            </div>
          )}
        </div>
      )}

      <p className="hint-line bgm-legal">{tr("数据来源：Bangumi (bgm.tv)")}</p>
    </section>
  );
}

/** 错误码 → 可操作提示（保持错误原文可复制）。 */
export function describeBgmError(message: string): string | null {
  const code = message.match(/\[(BGM_[A-Z_]+)\]/)?.[1] ?? null;
  if (code === null) return null;
  switch (code) {
    case "BGM_INVALID_KEYWORD":
      return tr("请输入搜索关键词。");
    case "BGM_INVALID_TYPE_FILTER":
      return tr("类型过滤无效。");
    case "BGM_INVALID_SUBJECT_ID":
      return tr("条目无效：请重新搜索并点选。");
    case "BGM_INVALID_OUTPUT_PATH":
      return tr("请选择抓取产物文件，或填写绝对路径。");
    case "BGM_INVALID_MEDIA_KIND":
      return tr("媒体类型无效。");
    case "BGM_NOT_IN_DATABASE":
      return tr("Bangumi 未收录或条目对未登录请求不可见；可换关键词或手动填写。");
    case "BGM_NETWORK_FAILURE":
    case "BGM_RATE_LIMITED":
      return tr("网络或限流问题，请稍后重试。");
    case "BGM_SERVER_ERROR":
      return tr("Bangumi 服务器错误：稍后重试。");
    case "BGM_REDIRECT_REJECTED":
      return tr("请求被重定向到白名单外域名，已拒绝使用该响应（安全策略）。");
    case "BGM_RESPONSE_TOO_LARGE":
      return tr("响应超过上限（JSON ≤1 MiB），已中止。");
    case "BGM_COVER_HOST_REJECTED":
      return tr("封面域名不在白名单，已拒绝下载。");
    case "BGM_IO_ERROR":
      return tr("写盘失败：请检查输出目录权限/空间/路径。");
    default:
      return null;
  }
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

function formatDuration(seconds: number): string {
  const minutes = Math.floor(seconds / 60);
  const remaining = seconds % 60;
  return remaining === 0 ? `${minutes}:00` : `${minutes}:${String(remaining).padStart(2, "0")}`;
}
