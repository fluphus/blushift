/**
 * CD 元数据源 UI（R89–R92）：
 * - {@link CdMetadataCandidates}：多源候选列表 + 来源状态徽标（统一 DTO；来源标记）。
 * - {@link CdMetadataSettingsCard}：自动查询开关 / iTunes storefront / Discogs token /
 *   实验性平台源风险确认（设置持久化走后端 `cd_metadata_settings_*`）。
 *
 * 安全/诚实边界：
 * - 不伪造候选/状态：全部字段来自后端，缺失显示「—」；
 * - Discogs token 输入框只单向提交，页面不回显明文（后端只返回 `discogsTokenConfigured`）；
 * - 实验性平台源开启必须勾选风险确认（后端同样强校验，UI 不是唯一防线）。
 */

import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";

import { copyText } from "../lib/clipboard";
import {
  isSameCandidate,
  metadataCandidateSummary,
  metadataSourceBadgeClass,
  metadataSourceLabel,
} from "../lib/cd";
import { cdMetadataSettingsSet, toErrorMessage } from "../lib/ipc";
import type {
  CdMetadataCandidateDto,
  CdMetadataSettingsDto,
  CdMetadataSettingsUpdateDto,
  CdMetadataSourceDto,
  CdMetadataSourceStatusDto,
} from "../lib/types";

/* ─── 候选列表 ─────────────────────────────────────────────────────────── */

export interface CdMetadataCandidateSelection {
  source: CdMetadataSourceDto;
  id: string;
}

export interface CdMetadataCandidatesProps {
  candidates: CdMetadataCandidateDto[];
  sources: CdMetadataSourceStatusDto[];
  selected: CdMetadataCandidateSelection | null;
  disabled: boolean;
  onSelect: (candidate: CdMetadataCandidateDto) => void;
  /** 单选组名（同一页面多处候选列表必须不同；默认 `cd-metadata-candidate`）。 */
  name?: string;
  /** 列表标题（默认「候选…」）。 */
  legend?: string;
  /** 空列表提示。 */
  emptyHint?: string;
}

/** 来源状态徽标样式：found=ok，offline/error=warn/error，disabled/notChecked=neutral。 */
function sourceStatusBadgeClass(status: CdMetadataSourceStatusDto["status"]): string {
  switch (status) {
    case "found":
      return "ok";
    case "offline":
    case "notFound":
      return "warn";
    case "error":
      return "error";
    default:
      return "neutral";
  }
}

export function CdMetadataCandidates({
  candidates,
  sources,
  selected,
  disabled,
  onSelect,
  name = "cd-metadata-candidate",
  legend,
  emptyHint = tr("没有候选：可手工填写元数据，或检查网络与来源设置。"),
}: CdMetadataCandidatesProps) {
  return (
    <div className="cd-metadata-candidates">
      {sources.length > 0 && (
        <div className="cd-row cd-source-statuses" aria-label={tr("元数据来源状态")}>
          {sources.map((status) => (
            <span key={status.source} title={status.message ?? undefined}>
              <span className={`badge ${sourceStatusBadgeClass(status.status)}`}>
                {metadataSourceLabel(status.source)}：{status.status}
              </span>
            </span>
          ))}
        </div>
      )}
      {candidates.length === 0 ? (
        <p className="hint-line">{emptyHint}</p>
      ) : (
        <fieldset className="cd-releases">
          <legend>
            {legend ?? tr("候选（{0}；已按来源优先级与匹配度排序）", candidates.length)}
          </legend>
          {candidates.map((candidate) => (
            <label
              className="cd-release"
              key={`${candidate.source}:${candidate.id}`}
              title={
                candidate.kind === "track"
                  ? tr("单曲候选：曲目列表可能不可得")
                  : (candidate.sourceUrl ?? undefined)
              }
            >
              <input
                type="radio"
                name={name}
                value={`${candidate.source}:${candidate.id}`}
                checked={isSameCandidate(candidate, selected)}
                onChange={() => onSelect(candidate)}
                disabled={disabled}
              />
              <span className="cd-release-body">
                <span className="cd-release-title">
                  <span className={`badge ${metadataSourceBadgeClass(candidate.source)}`}>
                    {metadataSourceLabel(candidate.source)}
                  </span>{" "}
                  {candidate.title !== "" ? candidate.title : tr("（无标题）")}
                  {candidate.experimental && <span className="badge warn">{tr("实验性/未验证")}</span>}
                  {candidate.kind === "track" && <span className="badge neutral">{tr("单曲")}</span>}
                  {candidate.releaseStatus !== null && (
                    <span className="badge neutral">{candidate.releaseStatus}</span>
                  )}
                </span>
                <span className="cd-release-meta">{metadataCandidateSummary(candidate)}</span>
                {candidate.sourceUrl !== null && (
                  <span className="cd-release-reasons">{tr("来源 · {0}", candidate.sourceUrl)}</span>
                )}
              </span>
            </label>
          ))}
        </fieldset>
      )}
    </div>
  );
}

/* ─── 设置卡 ───────────────────────────────────────────────────────────── */

export interface CdMetadataSettingsCardProps {
  settings: CdMetadataSettingsDto | null;
  /** 设置读取/加载中。 */
  loading: boolean;
  /** 保存成功后把最新设置回传父组件（父组件据此决定自动查询行为）。 */
  onSaved: (settings: CdMetadataSettingsDto) => void;
  /** 抓轨/查询进行中：禁用保存（避免配置半途变化）。 */
  disabled: boolean;
}

/** 常用 iTunes storefront（输入框仍允许任意两位国家码）。 */
const COMMON_STOREFRONTS: Array<{ value: string; label: string }> = [
  { value: "us", get label() { return tr("美国 (us)"); } },
  { value: "jp", get label() { return tr("日本 (jp)"); } },
  { value: "gb", get label() { return tr("英国 (gb)"); } },
  { value: "de", get label() { return tr("德国 (de)"); } },
  { value: "fr", get label() { return tr("法国 (fr)"); } },
  { value: "hk", get label() { return tr("香港 (hk)"); } },
  { value: "tw", get label() { return tr("台湾 (tw)"); } },
  { value: "cn", get label() { return tr("中国大陆 (cn)"); } },
  { value: "kr", get label() { return tr("韩国 (kr)"); } },
  { value: "au", get label() { return tr("澳大利亚 (au)"); } },
  { value: "ca", get label() { return tr("加拿大 (ca)"); } },
];

function CopyPathButton({ text, label }: { text: string; label: string }) {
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

export function CdMetadataSettingsCard({
  settings,
  loading,
  onSaved,
  disabled,
}: CdMetadataSettingsCardProps) {
  const [autoLookup, setAutoLookup] = useState(false);
  const [autoBeforeRip, setAutoBeforeRip] = useState(false);
  const [itunesEnabled, setItunesEnabled] = useState(true);
  const [itunesCover, setItunesCover] = useState(true);
  const [storefront, setStorefront] = useState("us");
  const [discogsEnabled, setDiscogsEnabled] = useState(false);
  const [discogsToken, setDiscogsToken] = useState("");
  const [clearToken, setClearToken] = useState(false);
  const [priorityDiscogsFirst, setPriorityDiscogsFirst] = useState(false);
  const [experimental, setExperimental] = useState(false);
  const [riskConfirmed, setRiskConfirmed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  // 后端设置加载/刷新后同步本地表单（不覆盖用户正在输入时不会触发：父组件只在
  // settings 变化时更新，这里以 settings 为唯一来源）。
  useEffect(() => {
    if (settings === null) return;
    setAutoLookup(settings.autoLookupMetadata);
    setAutoBeforeRip(settings.autoLookupBeforeRip);
    setItunesEnabled(settings.itunesEnabled);
    setItunesCover(settings.itunesCoverCandidates);
    setStorefront(settings.itunesStorefront);
    setDiscogsEnabled(settings.discogsEnabled);
    setDiscogsToken("");
    setClearToken(false);
    setPriorityDiscogsFirst(settings.sourcePriority[0] === "discogs");
    setExperimental(settings.experimentalPlatformSources);
    setRiskConfirmed(false);
  }, [settings]);

  const save = useCallback(async () => {
    setBusy(true);
    setError(null);
    setNote(null);
    const update: CdMetadataSettingsUpdateDto = {
      autoLookupMetadata: autoLookup,
      autoLookupBeforeRip: autoBeforeRip,
      itunesEnabled,
      itunesCoverCandidates: itunesCover,
      itunesStorefront: storefront.trim().toLowerCase(),
      discogsEnabled,
      experimentalPlatformSources: experimental,
      // 只有「从关到开」需要风险确认；已开启时普通保存不需要重复确认。
      confirmExperimentalRisk: experimental && !(settings?.experimentalPlatformSources ?? false),
      sourcePriority: priorityDiscogsFirst
        ? ["discogs", "musicbrainz", "itunes"]
        : ["musicbrainz", "discogs", "itunes"],
    };
    if (discogsToken.trim() !== "") update.discogsToken = discogsToken.trim();
    if (clearToken) update.clearDiscogsToken = true;
    try {
      const saved = await cdMetadataSettingsSet(update);
      onSaved(saved);
      setDiscogsToken("");
      setClearToken(false);
      setNote(tr("设置已保存。"));
    } catch (saveError) {
      setError(toErrorMessage(saveError));
    } finally {
      setBusy(false);
    }
  }, [
    autoBeforeRip,
    autoLookup,
    clearToken,
    discogsEnabled,
    discogsToken,
    experimental,
    itunesCover,
    itunesEnabled,
    onSaved,
    priorityDiscogsFirst,
    settings?.experimentalPlatformSources,
    storefront,
  ]);

  const disabledAll = disabled || busy || loading;
  const experimentalNeedsConfirm =
    experimental && !(settings?.experimentalPlatformSources ?? false);
  const canSave = !experimentalNeedsConfirm || riskConfirmed;

  return (
    <section className="card" aria-label={tr("元数据源与自动查询")}>
      <div className="card-head">
        <h2 className="card-title">{tr("元数据源与自动查询")}</h2>
      </div>

      {loading && <p className="hint-line">{tr("正在读取元数据设置…")}</p>}
      {settings?.warning !== null && settings?.warning !== undefined && (
        <p className="hint-line" role="alert">
          {tr("设置读取警告 · {0}", settings.warning)}
        </p>
      )}

      <fieldset className="cd-settings-grid">
        <legend className="cd-subhead">{tr("自动查询")}</legend>
        <label className="check-row">
          <input
            type="checkbox"
            checked={autoLookup}
            onChange={(event) => setAutoLookup(event.target.checked)}
            disabled={disabledAll}
          />
          {tr("读取曲目后自动查询专辑信息")}
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={autoBeforeRip}
            onChange={(event) => setAutoBeforeRip(event.target.checked)}
            disabled={disabledAll}
          />
          {tr("元数据为空时，抓轨前自动查询（超时 15s）")}
        </label>
      </fieldset>

      <fieldset className="cd-settings-grid">
        <legend className="cd-subhead">{tr("来源")}</legend>
        <label className="check-row">
          <input
            type="checkbox"
            checked={itunesEnabled}
            onChange={(event) => setItunesEnabled(event.target.checked)}
            disabled={disabledAll}
          />
          {tr("iTunes Search API（公开，无需 key）")}
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={itunesCover}
            onChange={(event) => setItunesCover(event.target.checked)}
            disabled={disabledAll || !itunesEnabled}
          />
          {tr("iTunes 作为封面候选")}
        </label>
        <label className="cd-field">
          <span className="cd-field-label">{tr("iTunes storefront（两位国家码）")}</span>
          <input
            className="cd-input"
            type="text"
            list="cd-itunes-storefronts"
            value={storefront}
            maxLength={2}
            onChange={(event) => setStorefront(event.target.value)}
            disabled={disabledAll || !itunesEnabled}
            placeholder="us / jp / gb …"
          />
          <datalist id="cd-itunes-storefronts">
            {COMMON_STOREFRONTS.map((item) => (
              <option key={item.value} value={item.value}>
                {item.label}
              </option>
            ))}
          </datalist>
        </label>
        <label className="cd-field">
          <span className="cd-field-label">{tr("来源优先级")}</span>
          <select
            className="cd-input"
            value={priorityDiscogsFirst ? "discogs" : "musicbrainz"}
            onChange={(event) => setPriorityDiscogsFirst(event.target.value === "discogs")}
            disabled={disabledAll}
          >
            <option value="musicbrainz">{tr("MusicBrainz 优先（默认）")}</option>
            <option value="discogs">{tr("Discogs 优先")}</option>
          </select>
        </label>

        <label className="check-row">
          <input
            type="checkbox"
            checked={discogsEnabled}
            onChange={(event) => setDiscogsEnabled(event.target.checked)}
            disabled={disabledAll}
          />
          {tr("Discogs 第二源（需个人 access token）")}
        </label>
        <label className="cd-field">
          <span className="cd-field-label">
            Discogs personal access token（{settings?.discogsTokenConfigured ? tr("已配置") : tr("未配置")}）
          </span>
          <input
            className="cd-input"
            type="password"
            autoComplete="off"
            value={discogsToken}
            onChange={(event) => setDiscogsToken(event.target.value)}
            disabled={disabledAll}
            placeholder={
              settings?.discogsTokenConfigured
                ? tr("留空保持不变；输入新 token 覆盖")
                : tr("粘贴个人 access token")
            }
            spellCheck={false}
          />
        </label>
        <div className="cd-row">
          <label className="check-row">
            <input
              type="checkbox"
              checked={clearToken}
              onChange={(event) => setClearToken(event.target.checked)}
              disabled={disabledAll || !settings?.discogsTokenConfigured}
            />
            {tr("清除已保存的 Discogs token")}
          </label>
        </div>
      </fieldset>

      <fieldset className="cd-settings-grid">
        <legend className="cd-subhead">{tr("实验性平台 URL 源（默认关闭）")}</legend>
        <label className="check-row">
          <input
            type="checkbox"
            checked={experimental}
            onChange={(event) => {
              setExperimental(event.target.checked);
              if (!event.target.checked) setRiskConfirmed(false);
            }}
            disabled={disabledAll}
          />
          {tr("启用平台 URL 元数据（Apple Music / Spotify / 网易云单曲）")}
        </label>
        {experimentalNeedsConfirm && (
          <label className="check-row" role="alert">
            <input
              type="checkbox"
              checked={riskConfirmed}
              onChange={(event) => setRiskConfirmed(event.target.checked)}
              disabled={disabledAll}
            />
            {tr("我已知悉风险：实验功能，仅支持公开页面")}
          </label>
        )}
        <p className="hint-line">
          {tr("Apple Music 走 iTunes 匹配；Spotify 仅公开信息，可能无曲目表。")}
        </p>
      </fieldset>

      {error !== null && (
        <p className="hint-line" role="alert">
          {tr("保存失败 · {0}", error)}
        </p>
      )}
      {note !== null && <p className="hint-line">{note}</p>}

      <div className="cd-row">
        <button
          type="button"
          className="btn"
          onClick={() => void save()}
          disabled={disabledAll || !canSave}
          title={!canSave ? tr("开启实验性平台源前必须勾选风险确认") : undefined}
        >
          {busy ? tr("保存中…") : tr("保存元数据设置")}
        </button>
        {settings !== null && (
          <span className="mono cd-path-line">
            {settings.settingsPath}
            <CopyPathButton text={settings.settingsPath} label={tr("设置文件路径")} />
          </span>
        )}
      </div>
    </section>
  );
}
