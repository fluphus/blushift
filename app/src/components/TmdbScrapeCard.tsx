/**
 * R136：TMDB 影视元数据刮削卡（BD/DVD）。
 *
 * 行为边界：
 * - **只在用户点击「保存密钥 / 搜索 / 选中条目 / 应用」时联网**：进入页面不请求
 *   媒体数据、不后台轮询、不自动批量、不镜像数据库；预填片名不搜索；
 * - 密钥（TMDB v3 API Key 或 v4 Read Access Token）由用户输入，后端用 Windows
 *   DPAPI 加密保存在本机；UI 只显示「是否已配置」，可清除；密钥不写日志；
 * - 结果/详情海报：后端有界下载后返回 `dataUrl`（WebView CSP 的 `img-src` 不含
 *   远程 https，不能直接 `<img src="https://image.tmdb.org/…">`）；
 * - 用户选中条目 → `tmdb_movie` 拉详情；「应用」才写盘：
 *   - 文件目标：`<stem>.nfo` + `<stem>-poster.jpg`；目录目标：`movie.nfo` + `poster.jpg`；
 *   - **不重新封装/不修改 MKV**；覆盖已存在文件会在结果中列出；
 * - 数据来源 TMDB：必须保留「本产品使用 TMDB API 获取数据，但未获 TMDB 认可或认证」。
 */

import { tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ReactElement } from "react";
import { SearchBar } from "./SearchBar";
import { VideoFilters, type VideoSearch } from "./VideoSearch";

import { copyText } from "../lib/clipboard";
import {
  tmdbApply,
  tmdbMovie,
  tmdbSearch,
  tmdbSettingsGet,
  tmdbSettingsSet,
  toErrorMessage,
} from "../lib/ipc";
import type {
  TmdbApplyReportDto,
  TmdbCoverDto,
  TmdbMovieReportDto,
  TmdbSearchDto,
  TmdbSearchItemDto,
  TmdbSettingsDto,
} from "../lib/types";
import { ErrorNote } from "./ErrorNote";

/** 视频模式可选的输出文件（来自 BD/DVD 抓取结果）。 */
export interface TmdbApplyTarget {
  path: string;
  fileName: string;
}

export interface TmdbScrapeCardProps {
  search: VideoSearch;
  /** 整卡禁用（如抓取进行中）。 */
  disabled?: boolean;
  /** 禁用原因（显示给用户）。 */
  disabledReason?: string | null;
  /** 可应用的输出文件列表（为空时应用按钮禁用；抓轨完成后才有）。 */
  applyTargets?: TmdbApplyTarget[];
  /** 卡片标题（默认「在线刮削（TMDB）」）。 */
  title?: string;
}

/** 可选语言（TMDB `language` 参数）。 */
const LANGUAGE_OPTIONS: ReadonlyArray<{ value: string; label: string }> = [
  { value: "zh-CN", get label() { return tr("简体中文（zh-CN）"); } },
  { value: "zh-TW", get label() { return tr("繁体中文（zh-TW）"); } },
  { value: "ja", get label() { return tr("日本語（ja）"); } },
  { value: "en-US", label: "English（en-US）" },
];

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

function coverImage(cover: TmdbCoverDto | null, alt: string, className: string): ReactElement | null {
  if (cover !== null && cover.status === "fetched" && cover.dataUrl !== null) {
    return <img className={className} src={cover.dataUrl} alt={alt} width={120} height={120} />;
  }
  return null;
}

function coverStatusLabel(cover: TmdbCoverDto | null): string {
  if (cover === null) return tr("未加载");
  switch (cover.status) {
    case "fetched":
      return tr("已加载");
    case "noCover":
      return tr("无海报");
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

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

/** 解析年份输入：空白 → null；非四位数字 → 抛错（返回 [TMDB_INVALID_YEAR] 文案）。 */
function parseYearInput(raw: string): number | null {
  const trimmed = raw.trim();
  if (trimmed === "") return null;
  if (!/^\d{4}$/.test(trimmed)) {
    throw new Error(tr("[TMDB_INVALID_YEAR] 年份需为四位数字（如 2021），或留空"));
  }
  const year = Number(trimmed);
  if (year < 1870 || year > 2100) {
    throw new Error(tr("[TMDB_INVALID_YEAR] 年份需在 1870–2100 之间，或留空"));
  }
  return year;
}

/** 错误码 → 可操作提示（保持错误原文可复制）。 */
export function describeTmdbError(message: string): string | null {
  const code = message.match(/\[(TMDB_[A-Z_]+)\]/)?.[1] ?? null;
  if (code === null) return null;
  switch (code) {
    case "TMDB_API_KEY_MISSING":
      return tr("未配置 TMDB 密钥：展开「密钥与语言」填写并保存。");
    case "TMDB_INVALID_API_KEY":
      return tr("密钥格式不对，请检查后重试。");
    case "TMDB_AUTH_FAILED":
      return tr("TMDB 认证失败：密钥无效/过期或没有权限；请检查或重新保存密钥。");
    case "TMDB_INVALID_KEYWORD":
      return tr("请输入搜索关键词。");
    case "TMDB_INVALID_YEAR":
      return tr("年份留空或填写 1870–2100 的四位数字。");
    case "TMDB_INVALID_LANGUAGE":
      return tr("元数据语言无效。");
    case "TMDB_INVALID_MOVIE_ID":
      return tr("电影条目无效：请重新搜索并点选。");
    case "TMDB_INVALID_OUTPUT_PATH":
      return tr("请选择要写入的输出文件，或填写绝对路径。");
    case "TMDB_NOT_IN_DATABASE":
      return tr("TMDB 未收录/该 id 不是电影条目；可换关键词或手动填写元数据。");
    case "TMDB_NETWORK_FAILURE":
    case "TMDB_RATE_LIMITED":
      return tr("网络或限流问题，请稍后重试。");
    case "TMDB_SERVER_ERROR":
      return tr("TMDB 服务器错误：稍后重试。");
    case "TMDB_REDIRECT_REJECTED":
      return tr("请求被重定向到白名单外域名，已拒绝使用该响应（安全策略）。");
    case "TMDB_RESPONSE_TOO_LARGE":
      return tr("响应超过上限（JSON ≤1 MiB），已中止。");
    case "TMDB_COVER_HOST_REJECTED":
      return tr("海报域名不在白名单，已拒绝下载。");
    case "TMDB_COVER_TOO_LARGE":
      return tr("海报超过大小上限，已拒绝使用。");
    case "TMDB_KEY_PROTECT_FAILED":
      return tr("密钥无法加密保存，已拒绝写入。");
    case "TMDB_SETTINGS_INVALID":
      return tr("本机 TMDB 设置文件损坏/版本不兼容：已回退默认值，请重新保存密钥/语言。");
    case "TMDB_IO_ERROR":
      return tr("写盘失败：请检查输出目录权限/空间/路径。");
    default:
      return null;
  }
}

function searchItemBadges(item: TmdbSearchItemDto): ReactElement {
  return (
    <span className="bgm-badges">
      {item.year !== null && <span className="badge neutral">{item.year}</span>}
      {item.score !== null && <span className="badge ok">{tr("评分 {0}", item.score.toFixed(1))}</span>}
      {item.adult && <span className="badge warn">{tr("成人内容")}</span>}
      {item.originalLanguage !== null && (
        <span className="badge neutral">{item.originalLanguage}</span>
      )}
    </span>
  );
}

export function TmdbScrapeCard({
  search,
  disabled = false,
  disabledReason = null,
  applyTargets = [],
  title,
}: TmdbScrapeCardProps) {
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const [settings, setSettings] = useState<TmdbSettingsDto | null>(null);
  const [settingsBusy, setSettingsBusy] = useState(false);
  const [settingsError, setSettingsError] = useState<string | null>(null);
  const [settingsNote, setSettingsNote] = useState<string | null>(null);
  const [keyDraft, setKeyDraft] = useState("");
  const [language, setLanguage] = useState("zh-CN");

  const { keyword, saving: applyBusyInternal, setSaving: setApplyBusyInternal } = search;
  const [yearDraft, setYearDraft] = useState("");
  const [searchBusy, setSearchBusy] = useState(false);
  const [searchError, setSearchError] = useState<string | null>(null);
  const [searchResult, setSearchResult] = useState<TmdbSearchDto | null>(null);
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [detailBusy, setDetailBusy] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [detail, setDetail] = useState<TmdbMovieReportDto | null>(null);
  const [writePoster, setWritePoster] = useState(true);
  const [targetPath, setTargetPath] = useState("");
  const [applyError, setApplyError] = useState<string | null>(null);
  const [applyResult, setApplyResult] = useState<TmdbApplyReportDto | null>(null);
  const searchSeqRef = useRef(0);
  const detailSeqRef = useRef(0);

  const loadSettings = useCallback(async () => {
    setSettingsBusy(true);
    setSettingsError(null);
    try {
      const dto = await tmdbSettingsGet();
      if (!mountedRef.current) return;
      setSettings(dto);
      setLanguage(dto.language);
    } catch (error) {
      if (!mountedRef.current) return;
      setSettingsError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setSettingsBusy(false);
    }
  }, []);

  useEffect(() => {
    void loadSettings();
  }, [loadSettings]);

  // 输出文件变化时保持有效选择。
  useEffect(() => {
    if (applyTargets.length === 0) {
      setTargetPath("");
      return;
    }
    setTargetPath((current) =>
      applyTargets.some((target) => target.path === current) ? current : applyTargets.length === 1 ? applyTargets[0].path : "",
    );
  }, [applyTargets]);

  const configured = settings?.apiKeyConfigured ?? false;
  const busy =
    disabled || settingsBusy || searchBusy || detailBusy || applyBusyInternal;
  const titleText = title ?? tr("TMDB 影视");
  /** 本次会话临时输入的密钥（未保存）优先于本机保存密钥；空 = 用后端本机密钥。 */
  const sessionKey = keyDraft.trim() === "" ? null : keyDraft.trim();

  const resetSelection = useCallback(() => {
    detailSeqRef.current += 1;
    setSelectedId(null);
    setDetail(null);
    setDetailError(null);
    setDetailBusy(false);
    setApplyError(null);
    setApplyResult(null);
  }, []);

  const saveSettings = useCallback(async () => {
    setSettingsBusy(true);
    setSettingsError(null);
    setSettingsNote(null);
    try {
      const dto = await tmdbSettingsSet({
        apiKey: keyDraft.trim() === "" ? null : keyDraft.trim(),
        language,
      });
      if (!mountedRef.current) return;
      setSettings(dto);
      setLanguage(dto.language);
      setKeyDraft("");
      setSettingsNote(
        dto.apiKeyConfigured
          ? tr("密钥已保存到本机")
          : tr("设置已保存，密钥未配置"),
      );
    } catch (error) {
      if (!mountedRef.current) return;
      setSettingsError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setSettingsBusy(false);
    }
  }, [keyDraft, language]);

  const clearKey = useCallback(async () => {
    setSettingsBusy(true);
    setSettingsError(null);
    setSettingsNote(null);
    try {
      const dto = await tmdbSettingsSet({ clearApiKey: true, language });
      if (!mountedRef.current) return;
      setSettings(dto);
      setKeyDraft("");
      setSettingsNote(tr("已清除本机保存的 TMDB 密钥"));
    } catch (error) {
      if (!mountedRef.current) return;
      setSettingsError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setSettingsBusy(false);
    }
  }, [language]);

  const runSearch = useCallback(async () => {
    const trimmed = keyword.trim();
    if (disabled) return;
    if (trimmed === "") {
      setSearchError(tr("[TMDB_INVALID_KEYWORD] 请输入搜索关键词。"));
      return;
    }
    let year: number | null;
    try {
      year = parseYearInput(yearDraft);
    } catch (error) {
      setSearchError(toErrorMessage(error));
      return;
    }
    search.setKeyword(keyword);
    const seq = (searchSeqRef.current += 1);
    setSearchBusy(true);
    setSearchError(null);
    resetSelection();
    setSearchResult(null);
    try {
      const result = await tmdbSearch(trimmed, year, language, sessionKey);
      if (!mountedRef.current || seq !== searchSeqRef.current) return;
      setSearchResult(result);
    } catch (error) {
      if (!mountedRef.current || seq !== searchSeqRef.current) return;
      setSearchError(toErrorMessage(error));
    } finally {
      if (mountedRef.current && seq === searchSeqRef.current) setSearchBusy(false);
    }
  }, [disabled, keyword, language, resetSelection, search.setKeyword, sessionKey, yearDraft]);

  const selectMovie = useCallback(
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
        const report = await tmdbMovie(id, language, sessionKey);
        if (!mountedRef.current || seq !== detailSeqRef.current) return;
        setDetail(report);
      } catch (error) {
        if (!mountedRef.current || seq !== detailSeqRef.current) return;
        setDetailError(toErrorMessage(error));
      } finally {
        if (mountedRef.current && seq === detailSeqRef.current) setDetailBusy(false);
      }
    },
    [disabled, language, sessionKey],
  );

  const apply = useCallback(async () => {
    if (detail === null || disabled) return;
    if (targetPath.trim() === "") {
      setApplyError(
        tr("[TMDB_INVALID_OUTPUT_PATH] 请选择要写入的输出文件。"),
      );
      return;
    }
    setApplyBusyInternal(true);
    setApplyError(null);
    setApplyResult(null);
    try {
      const report = await tmdbApply(
        targetPath.trim(),
        detail.movie.id,
        writePoster,
        language,
        sessionKey,
      );
      if (!mountedRef.current) return;
      setApplyResult(report);
    } catch (error) {
      if (!mountedRef.current) return;
      setApplyError(toErrorMessage(error));
    } finally {
      if (mountedRef.current) setApplyBusyInternal(false);
    }
  }, [detail, disabled, language, sessionKey, setApplyBusyInternal, targetPath, writePoster]);

  const resultSummary = useMemo(() => {
    if (searchResult === null) return null;
    const count = searchResult.items.length;
    const parts = [count < searchResult.total ? tr("显示前 {0} 项，共 {1} 项", count, searchResult.total) : tr("{0} 个结果", count)];
    if (searchResult.fromCache && searchResult.cacheAgeSeconds !== null) {
      parts.push(tr("缓存结果（{0} 分钟前）", Math.max(1, Math.round(searchResult.cacheAgeSeconds / 60))));
    }
    parts.push(tr("语言 {0}", searchResult.language));
    return parts.join(" · ");
  }, [uiLanguage(), searchResult]);

  function resetSearch() {
    resetSelection();
    setSearchResult(null);
    setSearchError(null);
  }

  return (
    <section className="bgm-card tmdb-card" aria-label={titleText}>
      <SearchBar label={tr("TMDB 搜索关键词")} placeholder={tr("搜索电影名")}
        value={keyword} onSearch={() => void runSearch()} disabled={busy} busy={searchBusy}
        onChange={(text) => { resetSearch(); search.setKeyword(text); }}>
        <VideoFilters search={search} disabled={busy} onReset={resetSearch} />
        <input type="text" inputMode="numeric" maxLength={4} value={yearDraft} disabled={busy}
          onChange={(event) => {
            resetSearch();
            setYearDraft(event.target.value.replace(/[^\d]/g, ""));
          }}
          placeholder={tr("年份（可选）")} aria-label={tr("TMDB 年份过滤")} />
      </SearchBar>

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

      {settingsError !== null && (
        <ErrorNote
          title={tr("TMDB 设置读取失败")}
          message={settingsError}
          onDismiss={() => setSettingsError(null)}
        />
      )}

      <details className="cd-diagnostics tmdb-credentials" open={!!settings && !configured}>
        <summary>{tr("密钥与语言")}<span className="muted">{settings && (configured ? tr("已配置") : tr("尚未配置"))}</span></summary>
        <div className="cd-row" style={{ marginTop: 8 }}>
          <label className="cd-field" style={{ flex: "1 1 320px" }}>
            <span className="cd-field-label">
              {tr("TMDB API Key 或 Read Access Token")}
            </span>
            <input
              className="cd-input"
              type="password"
              autoComplete="off"
              value={keyDraft}
              onChange={(event) => setKeyDraft(event.target.value)}
              disabled={settingsBusy}
              spellCheck={false}
              placeholder={
                configured
                  ? tr("留空使用已保存密钥")
                  : tr("粘贴 API Key 或 Read Access Token")
              }
              aria-label={tr("TMDB 密钥")}
            />
          </label>
          <button
            type="button"
            className="btn"
            onClick={() => void saveSettings()}
            disabled={settingsBusy || (keyDraft.trim() === "" && language === settings?.language)}
          >
            {settingsBusy ? tr("保存中…") : tr("保存到本机")}
          </button>
          <button
            type="button"
            className="btn small ghost"
            onClick={() => void clearKey()}
            disabled={settingsBusy || !configured}
            title={tr("清除本机保存的 TMDB 密钥")}
          >
            {tr("清除密钥")}
          </button>
        </div>
        <div className="cd-row">
          <label className="cd-field">
            <span className="cd-field-label">{tr("元数据语言")}</span>
            <select
              className="cd-select"
              value={language}
              onChange={(event) => { resetSearch(); setLanguage(event.target.value); }}
              disabled={busy}
              aria-label={tr("TMDB 元数据语言")}
            >
              {LANGUAGE_OPTIONS.map((option) => (
                <option key={option.value} value={option.value}>
                  {option.label}
                </option>
              ))}
            </select>
          </label>
        </div>
        {settings?.warning !== null && settings?.warning !== undefined && (
          <p className="hint-line" role="alert">
            {tr("设置读取警告 · {0}", settings.warning)}
          </p>
        )}
        {settingsNote !== null && <p className="hint-line">{settingsNote}</p>}
        {settings !== null && (
          <p className="mono cd-path-line">
            {tr("设置文件：")}{settings.settingsPath}
            <CopyButton text={settings.settingsPath} label={tr("设置文件路径")} />
          </p>
        )}
      </details>

      {searchError !== null && (
        <ErrorNote
          title={tr("TMDB 搜索失败")}
          message={searchError}
          hint={describeTmdbError(searchError)}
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
                  <li key={`tmdb-search-warning-${index}`}>{warning}</li>
                ))}
              </ul>
            </details>
          )}
          {searchResult.items.length === 0 ? (
            <p className="muted" role="status">
              {tr("没有匹配电影，换个关键词或年份。")}
            </p>
          ) : (
            <fieldset className="cd-releases bgm-results">
              <legend>{resultSummary}</legend>
              {searchResult.items.map((item) => (
                <label className="cd-release bgm-result" key={`tmdb-${item.id}`} title={item.tmdbUrl}>
                  <input
                    type="radio"
                    name="tmdb-search-result"
                    value={item.id}
                    checked={selectedId === item.id}
                    onChange={() => void selectMovie(item.id)}
                    disabled={disabled || searchBusy || applyBusyInternal}
                  />
                  {coverImage(item.cover, tr("{0} 海报", item.title), "bgm-thumb")}
                  <span className="cd-release-body">
                    <span className="cd-release-title">
                      {item.title}
                      {item.originalTitle !== "" && item.originalTitle !== item.title && (
                        <span className="muted">（{item.originalTitle}）</span>
                      )}
                    </span>
                    <span className="cd-release-meta">
                      {searchItemBadges(item)}
                    </span>
                    {item.overview !== null && (
                      <span className="cd-release-reasons">
                        {item.overview.length > 120
                          ? `${item.overview.slice(0, 120)}…`
                          : item.overview}
                      </span>
                    )}
                    {item.cover?.message && (
                      <span className="cd-release-reasons">{tr("海报 · {0}", item.cover.message)}</span>
                    )}
                  </span>
                </label>
              ))}
            </fieldset>
          )}
        </>
      )}

      {detailBusy && <p className="muted" role="status">{tr("正在获取电影详情…")}</p>}
      {detailError !== null && (
        <ErrorNote
          title={tr("TMDB 详情获取失败")}
          message={detailError}
          hint={describeTmdbError(detailError)}
          onDismiss={() => setDetailError(null)}
        />
      )}

      {detail !== null && (
        <div className="bgm-detail">
          <div className="cd-cover-row">
            {coverImage(detail.movie.cover, tr("电影海报"), "cd-cover")}
            <div className="cd-cover-meta">
              <div>
                {tr("海报预览：")}<strong>{coverStatusLabel(detail.movie.cover)}</strong>
                {detail.movie.cover?.width !== null &&
                  detail.movie.cover?.width !== undefined &&
                  ` · ${detail.movie.cover.width}×${detail.movie.cover.height ?? "?"}`}
                {detail.movie.cover?.bytes !== null &&
                  detail.movie.cover?.bytes !== undefined &&
                  ` · ${formatBytes(detail.movie.cover.bytes)}`}
              </div>
              {detail.movie.cover?.cachePath !== null &&
                detail.movie.cover?.cachePath !== undefined && (
                  <div className="mono cd-path-line">
                    {detail.movie.cover.cachePath}
                    <CopyButton text={detail.movie.cover.cachePath} label={tr("海报缓存路径")} />
                  </div>
                )}
              {detail.movie.posterUrl !== null && (
                <div className="mono cd-path-line">
                  {detail.movie.posterUrl}
                  <CopyButton text={detail.movie.posterUrl} label={tr("海报来源 URL")} />
                </div>
              )}
              {detail.movie.cover?.message !== null &&
                detail.movie.cover?.message !== undefined && (
                  <div className="muted">{detail.movie.cover.message}</div>
                )}
            </div>
          </div>

          <h3 className="bgm-detail-title">
            {detail.movie.title}
            {detail.movie.originalTitle !== "" && detail.movie.originalTitle !== detail.movie.title && (
              <span className="muted"> · {detail.movie.originalTitle}</span>
            )}
          </h3>
          <span className="bgm-badges">
            {detail.movie.year !== null && (
              <span className="badge neutral">{detail.movie.year}</span>
            )}
            {detail.movie.releaseDate !== null && (
              <span className="badge neutral">{detail.movie.releaseDate}</span>
            )}
            {detail.movie.runtimeMinutes !== null && (
              <span className="badge neutral">{tr("{0} 分钟", detail.movie.runtimeMinutes)}</span>
            )}
            {detail.movie.score !== null && (
              <span className="badge ok">{tr("评分 {0}", detail.movie.score.toFixed(1))}</span>
            )}
            {detail.movie.voteCount !== null && (
              <span className="badge neutral">{tr("{0} 票", detail.movie.voteCount)}</span>
            )}
            {detail.movie.adult && <span className="badge warn">{tr("成人内容")}</span>}
            {detail.movie.status !== null && (
              <span className="badge neutral">{detail.movie.status}</span>
            )}
          </span>
          <div className="mono cd-path-line">
            {detail.movie.tmdbUrl}
            <CopyButton text={detail.movie.tmdbUrl} label={tr("TMDB 电影页 URL")} />
          </div>
          {detail.warnings.length > 0 && (
            <details className="cd-diagnostics" open>
              <summary>{tr("详情警告（{0}）", detail.warnings.length)}</summary>
              <ul className="notes">
                {detail.warnings.map((warning, index) => (
                  <li key={`tmdb-detail-warning-${index}`}>{warning}</li>
                ))}
              </ul>
            </details>
          )}

          {detail.movie.tagline !== null && (
            <p className="muted">「{detail.movie.tagline}」</p>
          )}
          {detail.movie.overview !== null && (
            <p className="bgm-summary">{detail.movie.overview}</p>
          )}

          <dl className="bgm-infobox">
            {detail.movie.genres.length > 0 && (
              <div>
                <dt>{tr("类型")}</dt>
                <dd>{detail.movie.genres.join("、")}</dd>
              </div>
            )}
            {detail.movie.directors.length > 0 && (
              <div>
                <dt>{tr("导演")}</dt>
                <dd>{detail.movie.directors.join("、")}</dd>
              </div>
            )}
            {detail.movie.writers.length > 0 && (
              <div>
                <dt>{tr("编剧")}</dt>
                <dd>{detail.movie.writers.join("、")}</dd>
              </div>
            )}
            {detail.movie.studios.length > 0 && (
              <div>
                <dt>{tr("制作公司")}</dt>
                <dd>{detail.movie.studios.join("、")}</dd>
              </div>
            )}
            {detail.movie.countries.length > 0 && (
              <div>
                <dt>{tr("国家/地区")}</dt>
                <dd>{detail.movie.countries.join("、")}</dd>
              </div>
            )}
            {detail.movie.spokenLanguages.length > 0 && (
              <div>
                <dt>{tr("语言")}</dt>
                <dd>{detail.movie.spokenLanguages.join("、")}</dd>
              </div>
            )}
            {detail.movie.originalLanguage !== null && (
              <div>
                <dt>{tr("原始语言")}</dt>
                <dd>{detail.movie.originalLanguage}</dd>
              </div>
            )}
            {detail.movie.imdbId !== null && (
              <div>
                <dt>IMDb</dt>
                <dd className="mono">{detail.movie.imdbId}</dd>
              </div>
            )}
            {detail.movie.homepage !== null && (
              <div>
                <dt>{tr("官网")}</dt>
                <dd className="mono">{detail.movie.homepage}</dd>
              </div>
            )}
          </dl>

          {detail.movie.actors.length > 0 && (
            <details className="cd-diagnostics">
              <summary>{tr("演员（{0}）", detail.movie.actors.length)}</summary>
              <ul className="notes">
                {detail.movie.actors.map((actor, index) => (
                  <li key={`tmdb-actor-${index}-${actor.name}`}>
                    {actor.name}
                    {actor.character !== null && tr(" 饰 {0}", actor.character)}
                  </li>
                ))}
              </ul>
            </details>
          )}

          <div className="cd-row bgm-apply">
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
            <label className="check-row">
              <input
                type="checkbox"
                checked={writePoster}
                onChange={(event) => setWritePoster(event.target.checked)}
                disabled={busy}
              />
              {tr("下载并写入海报")}
            </label>
            <button
              type="button"
              className="btn primary"
              onClick={() => void apply()}
              disabled={busy || targetPath.trim() === "" || applyTargets.length === 0}
            >
              {applyBusyInternal ? tr("写入中…") : tr("写入 NFO 与海报")}
            </button>
          </div>

          {applyError !== null && (
            <ErrorNote
              title={tr("TMDB 应用失败")}
              message={applyError}
              hint={describeTmdbError(applyError)}
              onDismiss={() => setApplyError(null)}
            />
          )}

          {applyResult !== null && (
            <div className="bgm-written" role="status">
              <div>
                <strong>{tr("已写入 NFO 与海报")}</strong>
              </div>
              <ul className="notes">
                <li>
                  NFO：<span className="mono">{applyResult.nfoPath}</span>{" "}
                  <CopyButton text={applyResult.nfoPath} label={tr("NFO 路径")} />
                </li>
                {applyResult.posterPath !== null && (
                  <li>
                    {tr("海报：")}<span className="mono">{applyResult.posterPath}</span>{" "}
                    <CopyButton text={applyResult.posterPath} label={tr("海报路径")} />
                  </li>
                )}
              </ul>
              {applyResult.overwritten.length > 0 && (
                <div className="hint-line">
                  {tr("已覆盖文件 · {0}", applyResult.overwritten.join("；"))}
                </div>
              )}
              {applyResult.warnings.length > 0 && (
                <details className="cd-diagnostics" open>
                  <summary>{tr("写入警告（{0}）", applyResult.warnings.length)}</summary>
                  <ul className="notes">
                    {applyResult.warnings.map((warning, index) => (
                      <li key={`tmdb-apply-warning-${index}`}>{warning}</li>
                    ))}
                  </ul>
                </details>
              )}
            </div>
          )}
        </div>
      )}

      <p className="hint-line bgm-legal">{tr("本产品使用 TMDB API，但未获 TMDB 认可或认证")}</p>
    </section>
  );
}
