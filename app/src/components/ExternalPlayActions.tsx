/**
 * 外部播放器交接动作（场景②「抓完瞄两眼」）。
 *
 * 浏览器 WebUI 不能启动服务器上的 mpv：这里改为把**无损 HTTP Range 直链**（票据 15 分钟）
 * 或 `.m3u`（含同目录字幕）交给本地 mpv / PotPlayer / VLC / Infuse。桌面端只有配置了
 * SMB 前缀时才显示，保持普通桌面界面零杂项。
 *
 * - 浏览器里返回的 `http://127.0.0.1:<port>` 会替换为当前页面 origin（LAN/反代场景）；
 * - `.m3u` 通过临时 `<a download>` 触发，不打开新窗口、不引用外部脚本/图片（CSP 安全）；
 * - 音频（如 CD 抓轨 FLAC）可直接用原生 `<audio preload="none">` 试听，不转码。
 */

import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { copyText } from "../lib/clipboard";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { toErrorMessage, webuiMediaHandoff } from "../lib/ipc";
import type { MediaHandoffDto } from "../lib/types";
import { useToast } from "./Toast";

/** 与后端 `ALLOWED_MEDIA_EXTENSIONS` 的可播放子集一致（字幕不作为主媒体）。 */
const PLAYABLE_MEDIA_EXTENSIONS: ReadonlySet<string> = new Set([
  "mkv",
  "m2ts",
  "mp4",
  "flac",
  "mka",
]);

// Leave time to open the 15-minute ticket in another app. Never renew in
// the background, and don't use a stale response after a path change.
const TICKET_REUSE_MS = 14 * 60 * 1000;

/** 路径是否像可交接的媒体文件（仅用于显示入口，最终由后端白名单校验）。 */
export function isExternalPlayablePath(path: string): boolean {
  const match = /\.([a-z0-9]+)$/iu.exec(path.trim());
  return match !== null && PLAYABLE_MEDIA_EXTENSIONS.has(match[1].toLowerCase());
}

/** 浏览器 WebUI 内把服务地址换成当前页面同源地址（LAN / 反代）。 */
function resolveHandoffUrl(raw: string, isWebUi: boolean): string {
  if (!isWebUi || typeof window === "undefined") return raw;
  try {
    const url = new URL(raw, window.location.origin);
    return `${window.location.origin}${url.pathname}${url.search}${url.hash}`;
  } catch {
    return raw;
  }
}

export interface ExternalPlayActionsProps {
  /** 服务器本机上的媒体文件绝对路径（来自任务产物）。 */
  path: string;
  /** 结果表行内使用的紧凑布局。 */
  compact?: boolean;
}

export function ExternalPlayActions({ path, compact = false }: ExternalPlayActionsProps) {
  const toast = useToast();
  const { isWebUi, smbBaseUrl } = useHostCapabilities();
  const [handoff, setHandoff] = useState<MediaHandoffDto | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [showAudio, setShowAudio] = useState(false);
  const ticketTime = useRef(0);
  const generation = useRef(0);

  useEffect(() => {
    ticketTime.current = 0;
    setHandoff(null);
    setBusy(false);
    setError(null);
    setShowAudio(false);
    return () => { generation.current++; };
  }, [path]);

  const ensureHandoff = useCallback(async (): Promise<MediaHandoffDto | null> => {
    const now = Date.now();
    if (handoff !== null && now >= ticketTime.current && now - ticketTime.current < TICKET_REUSE_MS) {
      return handoff;
    }
    const current = generation.current;
    setBusy(true);
    setError(null);
    try {
      const dto = await webuiMediaHandoff(path);
      if (current !== generation.current) return null;
      ticketTime.current = now;
      setHandoff(dto);
      return dto;
    } catch (handoffError) {
      if (current !== generation.current) return null;
      const raw = toErrorMessage(handoffError);
      setError(raw);
      toast.push({
        source: "user",
        kind: "error",
        title: tr("生成外部播放链接失败"),
        message: raw,
        autoDismissMs: 8000,
      });
      return null;
    } finally {
      if (current === generation.current) setBusy(false);
    }
  }, [handoff, path, toast]);

  const downloadPlaylist = useCallback(async () => {
    if (busy) return;
    const dto = await ensureHandoff();
    if (dto === null) return;
    const href = resolveHandoffUrl(dto.playlistUrl, isWebUi);
    const anchor = document.createElement("a");
    anchor.href = href;
    anchor.download = `${dto.fileName.replace(/\.[^./\\]+$/u, "")}.m3u`;
    anchor.rel = "noopener";
    anchor.style.display = "none";
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
  }, [busy, ensureHandoff, isWebUi]);

  const copyValue = useCallback(
    async (value: string, label: string) => {
      const ok = await copyText(value);
      toast.push({
        source: "user",
        kind: ok ? "success" : "warn",
        title: ok ? tr("已复制{0}", label) : tr("复制失败"),
        message: ok ? value : tr("剪贴板不可用，请手动选中复制。"),
        autoDismissMs: 4500,
      });
    },
    [toast],
  );

  if (!isWebUi && smbBaseUrl.trim() === "") return null;

  const streamUrl =
    handoff === null ? "" : resolveHandoffUrl(handoff.streamUrl, isWebUi);
  const subtitleCount = handoff?.subtitles.length ?? 0;

  return (
    <div
      className={`external-play-actions${compact ? " is-compact" : ""}`}
      role="group"
      aria-label={tr("外部播放器")}
    >
      <button
        type="button"
        className="btn small ghost external-play-btn"
        onClick={() => void downloadPlaylist()}
        disabled={busy}
        title={
          busy
            ? tr("正在生成播放链接…")
            : tr("下载 .m3u 播放列表（含同目录字幕，链接 15 分钟内有效）")
        }
      >
        {busy ? tr("生成中…") : tr("外部播放器 (.m3u)")}
      </button>

      {handoff !== null && (
        <>
          <button
            type="button"
            className="btn small ghost external-play-btn"
            disabled={busy}
            onClick={async () => {
              const dto = await ensureHandoff();
              if (dto) await copyValue(resolveHandoffUrl(dto.streamUrl, isWebUi), tr("无损直链"));
            }}
            title={tr("复制无损直链，供本地 mpv / VLC / PotPlayer 播放")}
          >
            {tr("复制直链")}
          </button>
          {handoff.smbPath !== null && (
            <button
              type="button"
              className="btn small ghost external-play-btn"
              onClick={() => void copyValue(handoff.smbPath ?? "", tr("SMB 路径"))}
              title={handoff.smbPath}
            >
              {tr("复制 SMB")}
            </button>
          )}
          {handoff.isAudio && (
            <button
              type="button"
              className={`btn small ghost external-play-btn${showAudio ? " primary" : ""}`}
              aria-pressed={showAudio}
              disabled={busy && !showAudio}
              onClick={async () => {
                if (showAudio) setShowAudio(false);
                else if (await ensureHandoff()) setShowAudio(true);
              }}
              title={tr("浏览器原生无损试听（不转码）")}
            >
              {showAudio ? tr("收起试听") : tr("试听")}
            </button>
          )}
          {subtitleCount > 0 && (
            <span className="badge neutral external-play-subtitles">
              {tr("含 {0} 个字幕", subtitleCount)}
            </span>
          )}
        </>
      )}

      {showAudio && handoff?.isAudio === true && (
        <audio
          className="external-play-audio"
          controls
          preload="none"
          src={streamUrl}
          aria-label={tr("试听 {0}", handoff.fileName)}
        />
      )}

      {error !== null && (
        <div className="capability-note is-warn" role="alert" title={error}>
          {tr("无法打开外部播放 · {0}", error.length > 120 ? `${error.slice(0, 120)}…` : error)}
        </div>
      )}
    </div>
  );
}
