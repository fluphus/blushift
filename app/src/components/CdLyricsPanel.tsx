/**
 * R107：可选歌词面板（LRCLIB，默认关闭；仅个人使用）。
 *
 * - 设置卡：启用开关（直接说明个人归档用途）、写入模式、`LYRICS` / `.lrc`
 *   与两个可选兼容标签开关；设置持久化走后端 `cd_lyrics_settings_*`；
 * - 「获取歌词」：按专辑/曲目 + 时长逐轨查询 LRCLIB，展示候选（来源 / 是否
 *   instrumental / plain / synced 可用性 / 匹配理由），用户逐轨单选；
 * - 手动导入本地 `.lrc`/`.txt`（绝对路径，覆盖单轨；抓轨时后端重新读取文件）；
 * - **法律边界**：歌词来自社区数据库，版权归权利人；本功能只用于个人本地归档，
 *   Blushift 不内置、不转存、不再分发歌词库。歌词正文不写日志。
 *
 * 诚实边界：不伪造候选/状态；失败/无匹配只显示原因，不阻断抓轨；候选正文只在
 * 当前页面选择与本次抓轨请求中使用。
 */

import { labels, tr } from "../i18n/text.ts";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import {
  CdRipLyricsDto,
  CdRipTrackLyricsDto,
  CdLyricsCandidateDto,
  CdLyricsImportDto,
  CdLyricsLookupDto,
  CdLyricsTrackDto,
  CdLyricsMode,
  CdLyricsSettingsDto,
} from "../lib/types";
import {
  cdLyricsImport,
  cdLyricsLookup,
  cdLyricsSettingsGet,
  cdLyricsSettingsSet,
  dialogPickFile,
  toErrorMessage,
} from "../lib/ipc";
import { useToast } from "./Toast";

/** 单轨查询参数（来自 TOC/元数据编辑区）。 */
export interface CdLyricsAudioTrack {
  number: number;
  title: string;
  artist: string;
  /** 时长（毫秒；来自 TOC 帧数）。 */
  durationMs: number | null;
}

export interface CdLyricsPanelProps {
  /** 每次换盘、弹盘或重探都会产生新的歌词工作区。 */
  probeGeneration: number;
  /** 查询完成前切走时，原请求随当前工作区失效。 */
  isCurrentDisc: () => boolean;
  /** 当前 CD 的音频轨（TOC 顺序）。 */
  audioTracks: CdLyricsAudioTrack[];
  /** 专辑名（用户编辑/候选选择后的值；可为空）。 */
  album: string;
  /** 专辑艺术家。 */
  albumArtist: string;
  /** 抓轨进行中：禁止修改（避免请求半途变化）。 */
  disabled: boolean;
  /** 选择变化时回传抓轨请求用的歌词载荷（`null` = 不写歌词）。 */
  onLyricsChange: (lyrics: CdRipLyricsDto | null) => void;
}

/** 候选稳定 key（与选择状态一致；仅前端使用）。 */
export function lyricsCandidateKey(candidate: CdLyricsCandidateDto): string {
  return `${candidate.source}:${candidate.lrclibId ?? candidate.trackName ?? "-"}`;
}

/** 在查询结果中按轨道号 + key 找候选（找不到返回 null，不伪造）。 */
function findCandidate(
  lookup: CdLyricsLookupDto | null,
  number: number,
  key: string,
): CdLyricsCandidateDto | null {
  const track = lookup?.tracks.find((candidate) => candidate.number === number);
  return track?.candidates.find((candidate) => lyricsCandidateKey(candidate) === key) ?? null;
}

/** 从选择/导入状态构造抓轨请求载荷（无效项丢弃；空 → null）。 */
function buildLyricsPayload(
  selections: Record<number, string>,
  imports: Record<number, CdLyricsImportDto>,
  lookup: CdLyricsLookupDto | null,
): CdRipLyricsDto | null {
  const numbers = new Set<number>([
    ...Object.keys(selections).map((key) => Number(key)),
    ...Object.keys(imports).map((key) => Number(key)),
  ]);
  const tracks: CdRipTrackLyricsDto[] = [];
  for (const number of numbers) {
    const imported = imports[number];
    if (imported !== undefined) {
      // 手动导入：带路径（抓轨时后端重新读取）+ 预览正文（仅在文件读取失败前回退尝试）。
      tracks.push({
        number,
        source: "manual",
        importPath: imported.path,
        plainLyrics: imported.plainLyrics,
        syncedLyrics: imported.syncedLyrics,
      });
      continue;
    }
    const candidate = findCandidate(lookup, number, selections[number] ?? "");
    if (candidate === null) continue;
    tracks.push({
      number,
      source: candidate.source,
      lrclibId: candidate.lrclibId,
      plainLyrics: candidate.plainLyrics,
      syncedLyrics: candidate.syncedLyrics,
    });
  }
  tracks.sort((left, right) => left.number - right.number);
  return tracks.length === 0 ? null : { tracks };
}

const LYRICS_STATUS_LABELS: Record<CdLyricsTrackDto["status"], string> = labels({
  found: "已匹配",
  instrumental: "纯音乐",
  notFound: "未找到",
  offline: "离线",
  error: "查询失败",
  skipped: "已跳过",
  disabled: "未启用",
});

const MODE_LABELS: Record<CdLyricsMode, string> = labels({
  plain: "纯文本（LYRICS 标签）",
  synced: "同步歌词（.lrc 文件）",
  both: "两者都写（推荐）",
});

/** 启用个人归档并保存时一并提交用途确认。 */
function LyricsSettingsCard({
  settings,
  onSaved,
  disabled,
}: {
  settings: CdLyricsSettingsDto | null;
  onSaved: (settings: CdLyricsSettingsDto) => void;
  disabled: boolean;
}) {
  const [enabled, setEnabled] = useState(false);
  const [mode, setMode] = useState<CdLyricsMode>("plain");
  const [embedPlain, setEmbedPlain] = useState(true);
  const [writeLrc, setWriteLrc] = useState(true);
  const [unsyncedCompat, setUnsyncedCompat] = useState(false);
  const [syncedTag, setSyncedTag] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  useEffect(() => {
    if (settings === null) return;
    setEnabled(settings.enabled);
    setMode((settings.mode as CdLyricsMode) ?? "plain");
    setEmbedPlain(settings.embedPlain);
    setWriteLrc(settings.writeLrc);
    setUnsyncedCompat(settings.embedUnsyncedCompat);
    setSyncedTag(settings.embedSyncedTag);
  }, [settings]);

  const save = useCallback(async () => {
    if (busy) return;
    setError(null);
    setNote(null);
    setBusy(true);
    try {
      const saved = await cdLyricsSettingsSet({
        enabled,
        mode,
        embedPlain,
        writeLrc,
        embedUnsyncedCompat: unsyncedCompat,
        embedSyncedTag: syncedTag,
        confirmLegal: enabled && settings?.enabled !== true,
      });
      onSaved(saved);
      setNote(
        saved.enabled
          ? tr("已保存：{0} / {1}{2}", saved.mode, saved.embedPlain ? "LYRICS " : "", saved.writeLrc ? ".lrc" : "").trim()
          : tr("已关闭歌词功能"),
      );
    } catch (saveError) {
      setError(toErrorMessage(saveError));
    } finally {
      setBusy(false);
    }
  }, [
    busy,
    embedPlain,
    enabled,
    mode,
    onSaved,
    settings?.enabled,
    syncedTag,
    unsyncedCompat,
    writeLrc,
  ]);

  return (
    <div className="cd-lyrics-settings">
      <p className="hint-line">{tr("歌词来自 LRCLIB 社区数据库。")}</p>
      <div className="cd-row">
        <label className="check-row">
          <input
            type="checkbox"
            checked={enabled}
            disabled={disabled || busy}
            onChange={(event) => setEnabled(event.target.checked)}
          />
          <span>{tr("启用 LRCLIB 在线歌词查询，仅用于个人本地归档")}</span>
        </label>
      </div>
      <div className="cd-row cd-lyrics-mode">
        {(Object.keys(MODE_LABELS) as CdLyricsMode[]).map((value) => (
          <label className="check-row" key={value}>
            <input
              type="radio"
              name="cd-lyrics-mode"
              value={value}
              checked={mode === value}
              disabled={disabled || busy}
              onChange={() => setMode(value)}
            />
            <span>{MODE_LABELS[value]}</span>
          </label>
        ))}
      </div>
      <div className="cd-row">
        <label className="check-row">
          <input
            type="checkbox"
            checked={embedPlain}
            disabled={disabled || busy}
            onChange={(event) => setEmbedPlain(event.target.checked)}
          />
          <span>{tr("分轨 FLAC 写入 LYRICS（纯文本）")}</span>
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={writeLrc}
            disabled={disabled || busy}
            onChange={(event) => setWriteLrc(event.target.checked)}
          />
          <span>{tr("生成 <曲目>.lrc 同步歌词文件")}</span>
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={unsyncedCompat}
            disabled={disabled || busy}
            onChange={(event) => setUnsyncedCompat(event.target.checked)}
          />
          <span>{tr("额外写 UNSYNCEDLYRICS（兼容标签）")}</span>
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={syncedTag}
            disabled={disabled || busy}
            onChange={(event) => setSyncedTag(event.target.checked)}
          />
          <span>{tr("额外写 SYNCEDLYRICS 标签（体积较大）")}</span>
        </label>
      </div>
      <div className="cd-row">
        <button
          type="button"
          className="btn small"
          onClick={() => void save()}
          disabled={disabled || busy || settings === null}
        >
          {busy ? tr("保存中…") : tr("保存歌词设置")}
        </button>
        {settings !== null && (
          <span className="hint-line">
            {tr("设置文件 · {0}{1}", settings.settingsPath, settings.warning !== null ? tr("（读取警告：{0}）", settings.warning) : "")}
          </span>
        )}
      </div>
      {error !== null && <p className="hint-line" role="alert">{error}</p>}
      {note !== null && <p className="hint-line">{note}</p>}
    </div>
  );
}

export function CdLyricsPanel({ probeGeneration, ...trackProps }: CdLyricsPanelProps) {
  const [settings, setSettings] = useState<CdLyricsSettingsDto | null>(null);
  const [settingsError, setSettingsError] = useState<string | null>(null);
  const [resetCount, setResetCount] = useState(0);

  useEffect(() => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) return;
    let disposed = false;
    void cdLyricsSettingsGet()
      .then((loaded) => {
        if (!disposed) setSettings(loaded);
      })
      .catch((error: unknown) => {
        if (!disposed) setSettingsError(tr("读取歌词设置失败：{0}", toErrorMessage(error)));
      });
    return () => {
      disposed = true;
    };
  }, []);

  return (
    <fieldset className="cd-lyrics">
      <legend>{tr("歌词（可选 · LRCLIB）")}</legend>
      <LyricsSettingsCard
        settings={settings}
        disabled={trackProps.disabled}
        onSaved={(saved) => {
          setSettings(saved);
          setSettingsError(null);
          if (!saved.enabled) setResetCount((count) => count + 1);
        }}
      />
      {settingsError !== null && <p className="hint-line" role="alert">{settingsError}</p>}
      <CdTrackLyrics
        key={`${probeGeneration}:${resetCount}`}
        {...trackProps}
        enabled={settings?.enabled === true}
      />
    </fieldset>
  );
}

/** 当前 TOC 的逐轨候选、预览和手动导入。 */
function CdTrackLyrics({
  audioTracks,
  album,
  albumArtist,
  disabled,
  enabled,
  isCurrentDisc,
  onLyricsChange,
}: Omit<CdLyricsPanelProps, "probeGeneration"> & { enabled: boolean }) {
  const [lookup, setLookup] = useState<CdLyricsLookupDto | null>(null);
  const [lookupBusy, setLookupBusy] = useState(false);
  const [lookupError, setLookupError] = useState<string | null>(null);
  const [selections, setSelections] = useState<Record<number, string>>({});
  const [imports, setImports] = useState<Record<number, CdLyricsImportDto>>({});
  const [importTrack, setImportTrack] = useState<string>("");
  const [importPath, setImportPath] = useState("");
  const [importBusy, setImportBusy] = useState(false);
  const [importError, setImportError] = useState<string | null>(null);
  const lookupRequestRef = useRef<symbol | null>(null);
  const importRequestRef = useRef<symbol | null>(null);
  const pickerRequestRef = useRef<symbol | null>(null);
  const toast = useToast();

  useLayoutEffect(() => {
    setLookupBusy(false);
    return () => {
      lookupRequestRef.current = null;
    };
  }, [album, albumArtist, audioTracks, isCurrentDisc]);

  useLayoutEffect(() => {
    setImportBusy(false);
    return () => {
      importRequestRef.current = null;
      pickerRequestRef.current = null;
    };
  }, [isCurrentDisc]);

  /**
   * 歌词文件「浏览…」：取消 = null（不提示、不报错）；只写回路径输入框，
   * **不自动导入**（仍需选轨道后点「导入」；现有校验/错误展示不变）。
   */
  const browseImportFile = async () => {
    if (!isCurrentDisc()) return;
    const request = Symbol();
    pickerRequestRef.current = request;
    const isCurrentPick = () => isCurrentDisc() && pickerRequestRef.current === request;
    try {
      const picked = await dialogPickFile({
        title: tr("选择歌词文件"),
        filters: [
          { name: tr("歌词文件 (*.lrc;*.txt)"), extensions: ["lrc", "txt"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (!isCurrentPick() || picked === null) return;
      setImportPath(picked);
      setImportError(null);
    } catch (pickerError) {
      if (!isCurrentPick()) return;
      toast.pushError(
        tr("打开文件选择器失败"),
        pickerError,
        tr("仍可手动输入歌词文件路径。"),
        "user",
      );
    } finally {
      if (isCurrentPick()) pickerRequestRef.current = null;
    }
  };

  // 选择/导入变化 → 通知父组件（抓轨请求载荷；null = 不写歌词）。
  useLayoutEffect(() => {
    onLyricsChange(buildLyricsPayload(selections, imports, lookup));
  }, [imports, lookup, onLyricsChange, selections]);

  const audioNumbers = useMemo(
    () => new Set(audioTracks.map((track) => track.number)),
    [audioTracks],
  );

  const runLookup = useCallback(async () => {
    if (!isCurrentDisc() || lookupRequestRef.current !== null || disabled || !enabled || audioTracks.length === 0) {
      return;
    }
    const request = Symbol();
    lookupRequestRef.current = request;
    const isCurrentLookup = () => isCurrentDisc() && lookupRequestRef.current === request;
    setLookupBusy(true);
    setLookupError(null);
    try {
      const result = await cdLyricsLookup({
        album: album.trim() === "" ? null : album.trim(),
        albumArtist: albumArtist.trim() === "" ? null : albumArtist.trim(),
        tracks: audioTracks.map((track) => ({
          number: track.number,
          title: track.title.trim() === "" ? null : track.title.trim(),
          artist: track.artist.trim() === "" ? null : track.artist.trim(),
          durationMs: track.durationMs,
        })),
      });
      if (!isCurrentLookup()) return;
      setLookup(result);
      if (!result.enabled) {
        setLookupError(tr("请先启用在线歌词查询并保存。"));
      }
      // 清理已不在候选里的选择（避免把旧候选带进抓轨请求）。
      setSelections((current) => {
        const next: Record<number, string> = {};
        for (const [numberKey, key] of Object.entries(current)) {
          const number = Number(numberKey);
          if (findCandidate(result, number, key) !== null) next[number] = key;
        }
        return next;
      });
    } catch (error) {
      if (isCurrentLookup()) setLookupError(toErrorMessage(error));
    } finally {
      if (isCurrentLookup()) {
        lookupRequestRef.current = null;
        setLookupBusy(false);
      }
    }
  }, [album, albumArtist, audioTracks, disabled, enabled, isCurrentDisc]);

  const selectCandidate = useCallback((number: number, key: string) => {
    setSelections((current) => ({ ...current, [number]: key }));
    // 选择候选时取消该轨的手动导入（导入优先，避免隐式覆盖）。
    setImports((current) => {
      if (current[number] === undefined) return current;
      const next = { ...current };
      delete next[number];
      return next;
    });
  }, []);

  const clearTrack = useCallback((number: number) => {
    setSelections((current) => {
      if (current[number] === undefined) return current;
      const next = { ...current };
      delete next[number];
      return next;
    });
  }, []);

  const selectBestAll = useCallback(() => {
    if (lookup === null) return;
    const next: Record<number, string> = { ...selections };
    for (const track of lookup.tracks) {
      if (!audioNumbers.has(track.number)) continue;
      const best = track.candidates.find(
        (candidate) => candidate.hasSynced || candidate.hasPlain,
      );
      if (best !== undefined) next[track.number] = lyricsCandidateKey(best);
    }
    setSelections(next);
  }, [audioNumbers, lookup, selections]);

  const clearAll = useCallback(() => {
    setSelections({});
    setImports({});
  }, []);

  const targetImportTrack = importTrack === "" ? null : Number(importTrack);

  const runImport = useCallback(async () => {
    if (
      !isCurrentDisc() ||
      importRequestRef.current !== null ||
      disabled ||
      targetImportTrack === null ||
      !audioNumbers.has(targetImportTrack)
    ) {
      return;
    }
    const request = Symbol();
    importRequestRef.current = request;
    pickerRequestRef.current = null;
    const isCurrentImport = () => isCurrentDisc() && importRequestRef.current === request;
    setImportBusy(true);
    setImportError(null);
    try {
      const parsed = await cdLyricsImport(importPath.trim());
      if (!isCurrentImport()) return;
      setImports((current) => ({ ...current, [targetImportTrack]: parsed }));
      setSelections((current) => {
        if (current[targetImportTrack] === undefined) return current;
        const next = { ...current };
        delete next[targetImportTrack];
        return next;
      });
      setImportPath("");
    } catch (error) {
      if (isCurrentImport()) setImportError(toErrorMessage(error));
    } finally {
      if (isCurrentImport()) {
        importRequestRef.current = null;
        setImportBusy(false);
      }
    }
  }, [audioNumbers, disabled, importPath, isCurrentDisc, targetImportTrack]);

  const removeImport = useCallback((number: number) => {
    setImports((current) => {
      if (current[number] === undefined) return current;
      const next = { ...current };
      delete next[number];
      return next;
    });
  }, []);

  const wantedCount = new Set<number>([
    ...Object.keys(selections).map((key) => Number(key)),
    ...Object.keys(imports).map((key) => Number(key)),
  ]).size;

  return (
    <>
      <div className="cd-row cd-lyrics-actions">
        <button
          type="button"
          className="btn small"
          onClick={() => void runLookup()}
          disabled={disabled || lookupBusy || !enabled || audioTracks.length === 0}
          title={enabled ? tr("按专辑/曲目与时长查询 LRCLIB") : tr("请先启用歌词功能")}
        >
          {lookupBusy ? tr("查询中…") : tr("获取歌词")}
        </button>
        <button
          type="button"
          className="btn small ghost"
          onClick={selectBestAll}
          disabled={disabled || lookup === null || lookup.tracks.length === 0}
        >
          {tr("全选最佳候选")}
        </button>
        <button
          type="button"
          className="btn small ghost"
          onClick={clearAll}
          disabled={disabled || wantedCount === 0}
        >
          {tr("清除全部")}
        </button>
        <span className="hint-line">
          {lookup === null
            ? tr("未查询。")
            : tr("已选 {0} 轨；查询 {1} 轨（{2} 条提示）", wantedCount, lookup.tracks.length, lookup.warnings.length)}
        </span>
      </div>
      {lookupError !== null && (
        <p className="hint-line" role="alert">
          {lookupError}
        </p>
      )}
      {lookup !== null && lookup.warnings.length > 0 && (
        <ul className="cd-lyrics-warnings">
          {lookup.warnings.map((warning, index) => (
            <li key={index}>{warning}</li>
          ))}
        </ul>
      )}

      {lookup !== null && lookup.tracks.length > 0 && (
        <div className="cd-lyrics-tracks">
          {lookup.tracks.map((track) => {
            const imported = imports[track.number];
            const selectedKey = selections[track.number];
            return (
              <div className="cd-lyrics-track" key={track.number}>
                <div className="cd-lyrics-track-head">
                  <span className="badge neutral">{tr("音轨 {0}", String(track.number).padStart(2, "0"))}</span>
                  <span className="cd-lyrics-track-title">
                    {audioTracks.find((candidate) => candidate.number === track.number)?.title ||
                      tr("（未命名曲目）")}
                  </span>
                  <span
                    className={`badge ${
                      track.status === "found"
                        ? "ok"
                        : track.status === "instrumental"
                          ? "neutral"
                          : track.status === "notFound" || track.status === "skipped"
                            ? "warn"
                            : "error"
                    }`}
                  >
                    {LYRICS_STATUS_LABELS[track.status] ?? track.status}
                  </span>
                  {imported !== undefined && <span className="badge ok">{tr("手动导入")}</span>}
                </div>
                {track.message !== null && <p className="hint-line">{track.message}</p>}
                {imported !== undefined ? (
                  <div className="cd-lyrics-imported">
                    <span>
                      {tr("已导入 {0}（{1}{2}{3}）· {4}",
                        imported.format.toUpperCase(),
                        imported.plainLyrics !== null ? "plain " : "",
                        imported.syncedLyrics !== null ? "synced" : "",
                        imported.plainLyrics === null && imported.syncedLyrics === null
                        ? tr("无可写内容")
                        : "",
                        imported.path,
                      )}
                    </span>
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={() => removeImport(track.number)}
                      disabled={disabled}
                    >
                      {tr("移除导入")}
                    </button>
                  </div>
                ) : track.candidates.length === 0 ? (
                  <p className="hint-line">{tr("没有候选：可手动导入 .lrc/.txt。")}</p>
                ) : (
                  <div className="cd-lyrics-candidates">
                    {track.candidates.map((candidate) => {
                      const key = lyricsCandidateKey(candidate);
                      return (
                        <label className="cd-lyrics-candidate" key={key}>
                          <input
                            type="radio"
                            name={`cd-lyrics-candidate-${track.number}`}
                            checked={selectedKey === key}
                            disabled={disabled}
                            onChange={() => selectCandidate(track.number, key)}
                          />
                          <span className="cd-release-body">
                            <span className="cd-release-title">
                              <span className="badge neutral">{candidate.source}</span>
                              {candidate.instrumental && (
                                <span className="badge warn">{tr("纯音乐")}</span>
                              )}
                              {candidate.hasPlain && <span className="badge ok">plain</span>}
                              {candidate.hasSynced && <span className="badge ok">synced</span>}
                              <span className="badge neutral">{tr("得分 {0}", candidate.score)}</span>
                              <span className="cd-release-meta">
                                {candidate.trackName ?? tr("（无曲名）")}
                                {candidate.artistName !== null ? ` · ${candidate.artistName}` : ""}
                                {candidate.durationSecs !== null
                                  ? ` · ${Math.round(candidate.durationSecs)}s`
                                  : ""}
                              </span>
                            </span>
                            {candidate.reasons.length > 0 && (
                              <span className="cd-release-reasons">
                                {candidate.reasons.join("；")}
                              </span>
                            )}
                            {(candidate.plainLyrics !== null || candidate.syncedLyrics !== null) && (
                              <details className="cd-lyrics-preview">
                                <summary>{tr("预览歌词")}</summary>
                                {candidate.syncedLyrics !== null && (
                                  <pre>{candidate.syncedLyrics}</pre>
                                )}
                                {candidate.syncedLyrics === null && candidate.plainLyrics !== null && (
                                  <pre>{candidate.plainLyrics}</pre>
                                )}
                              </details>
                            )}
                          </span>
                        </label>
                      );
                    })}
                    {selectedKey !== undefined && (
                      <button
                        type="button"
                        className="btn small ghost"
                        onClick={() => clearTrack(track.number)}
                        disabled={disabled}
                      >
                        {tr("清除本轨选择")}
                      </button>
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}

      <div className="cd-lyrics-import">
        <span className="cd-subhead">{tr("手动导入 .lrc / .txt（覆盖单轨）")}</span>
        <div className="cd-row">
          <select
            className="cd-input"
            value={importTrack}
            disabled={disabled || importBusy}
            onChange={(event) => setImportTrack(event.target.value)}
            aria-label={tr("手动导入目标轨道")}
          >
            <option value="">{tr("选择轨道…")}</option>
            {audioTracks.map((track) => (
              <option key={track.number} value={String(track.number)}>
                {String(track.number).padStart(2, "0")} {track.title || tr("（未命名曲目）")}
              </option>
            ))}
          </select>
          <input
            className="cd-input"
            type="text"
            value={importPath}
            placeholder={tr("歌词文件完整路径，如 D:\\Lyrics\\01 - 曲名.lrc")}
            disabled={disabled || importBusy}
            onChange={(event) => setImportPath(event.target.value)}
          />
          <button
            type="button"
            className="btn small ghost"
            disabled={disabled || importBusy}
            title={tr("选择 .lrc / .txt 歌词文件")}
            onClick={() => void browseImportFile()}
          >
            {tr("浏览…")}
          </button>
          <button
            type="button"
            className="btn small"
            onClick={() => void runImport()}
            disabled={
              disabled ||
              importBusy ||
              targetImportTrack === null ||
              importPath.trim() === ""
            }
          >
            {importBusy ? tr("导入中…") : tr("导入")}
          </button>
        </div>
        {importError !== null && (
          <p className="hint-line" role="alert">
            {importError}
          </p>
        )}
        <p className="hint-line">
          {tr("支持 UTF-8 / UTF-16 BOM 文本（≤ 1 MiB）；LRC 自动剥离时间戳。")}
        </p>
      </div>
    </>
  );
}
