import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { tr } from "../i18n/text.ts";
import { useLanguage } from "../i18n/useLanguage";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { ChapterCaptureDto } from "../lib/types";
import { toErrorMessage } from "../lib/ipc";
import "./ChapterPreviewWindow.css";

/** 单屏校对时可让截图留在编辑器上方。只改变这一次预览的窗口状态。 */
function PinPreview() {
  const [pinned, setPinned] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const toggle = async () => {
    if (busy) return;
    setBusy(true);
    try {
      await getCurrentWindow().setAlwaysOnTop(!pinned);
      setPinned(!pinned);
      setFailed(false);
    } catch {
      setFailed(true);
    } finally {
      setBusy(false);
    }
  };
  return (
    <button type="button" className="menu-proof-pin" aria-pressed={pinned} disabled={busy}
      title={failed ? tr("当前桌面未能切换置顶，点击重试") : tr("校对时让菜单预览留在其他窗口上方")}
      onClick={() => void toggle()}>
      {failed ? tr("重试置顶") : pinned ? tr("取消置顶") : tr("置顶")}
    </button>
  );
}

const ZOOM_LEVELS = [0.25, 0.5, 0.75, 1, 1.5, 2, 3, 4];

/** 独立窗口只显示截图。缩放与移动不会改变主窗口的焦点、菜单播放或校对稿。 */
export function ChapterPreviewWindow({ host = window, image }: { host?: Window; image?: string | null }) {
  const { language } = useLanguage();
  useLayoutEffect(() => {
    host.document.documentElement.lang = language;
    host.document.title = tr("菜单预览 · Blushift");
  }, [host, language]);

  const [nativeImage, setNativeImage] = useState<string | null>(null);
  const [error, setError] = useState("");
  const [scale, setScale] = useState<number | null>(null);
  const [fit, setFit] = useState(1);
  const [width, setWidth] = useState(0);
  const frame = useRef<HTMLDivElement>(null);
  const picture = useRef<HTMLImageElement>(null);
  const drag = useRef<{ pointer: number; x: number; y: number } | null>(null);
  const anchor = useRef<{ x: number; y: number; left: number; top: number } | null>(null);
  const src = image === undefined ? nativeImage : image;

  // 指针缩放前记录所指文字在原图上的比例位置。适应窗口时排除两侧或上下的留黑。
  const rememberPoint = useCallback((pointer: { clientX: number; clientY: number }) => {
    const img = picture.current;
    const area = frame.current;
    if (!area || !img?.naturalWidth || !fit) return;
    const box = img.getBoundingClientRect();
    const viewport = area.getBoundingClientRect();
    const w = img.naturalWidth * (scale ?? fit);
    const h = img.naturalHeight * (scale ?? fit);
    anchor.current = {
      x: (pointer.clientX - box.left - (box.width - w) / 2) / w,
      y: (pointer.clientY - box.top - (box.height - h) / 2) / h,
      left: pointer.clientX - viewport.left,
      top: pointer.clientY - viewport.top,
    };
  }, [fit, scale]);

  useLayoutEffect(() => {
    const point = anchor.current;
    anchor.current = null;
    const img = picture.current;
    if (point && img && scale !== null) {
      frame.current?.scrollTo(img.clientWidth * point.x - point.left, img.clientHeight * point.y - point.top);
    }
  }, [scale]);


  const zoom = useCallback((direction: number) => {
    setScale((previous) => {
      const current = previous ?? fit;
      if (direction > 0) return ZOOM_LEVELS.find((level) => level > current + 0.001) ?? 4;
      return ZOOM_LEVELS.slice().reverse().find((level) => level < current - 0.001) ?? 0.25;
    });
  }, [fit]);

  useEffect(() => {
    if (image !== undefined) {
      setError("");
      return;
    }
    let revision = 0;
    const refresh = () => {
      const token = ++revision;
      setError("");
      setNativeImage(null);
      invoke<string>("chapter_preview_current")
        .then((url) => { if (token === revision) setNativeImage(url); })
        .catch((reason) => { if (token === revision) setError(toErrorMessage(reason)); });
    };
    host.addEventListener("blushift-menu-refresh", refresh);
    refresh();
    return () => {
      revision++;
      host.removeEventListener("blushift-menu-refresh", refresh);
    };
  }, [host, image]);

  const measure = useCallback(() => {
    const img = picture.current;
    const area = frame.current;
    if (!img?.naturalWidth || !area) return;
    setWidth(img.naturalWidth);
    setFit(Math.min(area.clientWidth / img.naturalWidth, area.clientHeight / img.naturalHeight));
  }, []);

  useLayoutEffect(() => {
    const area = frame.current;
    if (!area) return;
    const observer = new ResizeObserver(measure);
    observer.observe(area);
    return () => observer.disconnect();
  }, [measure]);

  useEffect(() => {
    const area = frame.current;
    const key = (event: KeyboardEvent) => {
      if (event.isComposing || event.altKey) return;
      if (event.key === "Escape") {
        if (image === undefined) void getCurrentWindow().close();
        else host.close();
      } else if (event.key === "+" || event.key === "=") zoom(1);
      else if (event.key === "-") zoom(-1);
      else if (event.key === "0") setScale(null);
      else if (event.key === "1") setScale(1);
      else return;
      event.preventDefault();
    };
    const wheel = (event: WheelEvent) => {
      if ((!event.ctrlKey && !event.metaKey) || !event.deltaY) return;
      event.preventDefault();
      const ratio = scale ?? fit;
      if (event.deltaY < 0 ? ratio >= 4 : ratio <= 0.25) return;
      rememberPoint(event);
      zoom(-event.deltaY);
    };
    host.addEventListener("keydown", key);
    area?.addEventListener("wheel", wheel, { passive: false });
    return () => {
      host.removeEventListener("keydown", key);
      area?.removeEventListener("wheel", wheel);
    };
  }, [fit, host, image, rememberPoint, scale, zoom]);

  return (
    <main className="menu-proof">
      <div className="menu-proof-frame" ref={frame} data-zoomed={scale !== null && scale > fit || undefined}
        onDoubleClick={(event) => {
          if (scale === null) rememberPoint(event);
          setScale(scale === null ? 1 : null);
        }}
        onPointerDown={(event) => {
          if (event.button !== 0 || scale === null || scale <= fit) return;
          const area = event.currentTarget;
          area.setPointerCapture(event.pointerId);
          drag.current = { pointer: event.pointerId, x: area.scrollLeft + event.clientX, y: area.scrollTop + event.clientY };
        }}
        onPointerMove={(event) => {
          const start = drag.current;
          if (!start || start.pointer !== event.pointerId) return;
          event.currentTarget.scrollTo(start.x - event.clientX, start.y - event.clientY);
        }}
        onLostPointerCapture={() => { drag.current = null; }}>
        {src && !error ? <img src={src} alt={tr("菜单截图")} ref={picture} draggable={false} onLoad={measure}
          data-fit={scale === null || !width || undefined}
          style={scale === null || !width ? undefined : { width: width * scale }}
          onError={() => setError(tr("菜单截图加载失败，请重新截取。"))} /> :
          <p role="status">{error || tr("正在载入菜单截图…")}</p>}
      </div>
      <div className="menu-proof-tools" role="group" aria-label={tr("菜单缩放")}>
        {image === undefined && <PinPreview />}
        <span className="menu-proof-hint">{tr("双击切换原图 · 放大后可拖动")}</span>
        <button type="button" aria-pressed={scale === null} onClick={() => setScale(null)} title={tr("适应窗口 (0)")}>{tr("适应窗口")}</button>
        <button type="button" aria-pressed={scale === 1} onClick={() => setScale(1)} title={tr("实际大小 (1)")}>{tr("原图")}</button>
        <button type="button" aria-label={tr("缩小")} onClick={() => zoom(-1)} disabled={(scale ?? fit) <= 0.25}>−</button>
        <output>{Math.round((scale ?? fit) * 100)}%</output>
        <button type="button" aria-label={tr("放大")} onClick={() => zoom(1)} disabled={(scale ?? fit) >= 4}>+</button>
      </div>
    </main>
  );
}

/** WebUI 在同源空白窗口渲染已取得的图片，绝不把缓存路径或会话令牌放到 URL。 */
export function useChapterPreviewWindow(
  scope: string, capture: ChapterCaptureDto | null, previewUrl: string | null, web: boolean,
) {
  const owner = useId();
  const viewing = useRef(false);
  const popup = useRef<Window | null>(null);
  const [browserHost, setBrowserHost] = useState<Window | null>(null);
  const [problem, setProblem] = useState("");
  const path = capture?.path ?? null;

  useLayoutEffect(() => {
    setProblem("");
    setBrowserHost(null);
    return () => {
      popup.current?.close();
      popup.current = null;
      if (viewing.current) void invoke("chapter_preview_window", { owner, action: "release" }).catch(() => {});
      viewing.current = false;
    };
  }, [owner, scope]);

  useEffect(() => {
    if (!viewing.current || !path) return;
    let current = true;
    void invoke("chapter_preview_window", { owner, action: "update", imagePath: path })
      .catch((reason) => { if (current) setProblem(toErrorMessage(reason)); });
    return () => { current = false; };
  }, [owner, path, capture?.capturedAtMs]);

  const open = () => {
    if (!path || !previewUrl) return;
    setProblem("");
    if (!web) {
      viewing.current = true;
      void invoke("chapter_preview_window", { owner, action: "open", imagePath: path })
        .catch((reason) => { if (viewing.current) setProblem(toErrorMessage(reason)); });
      return;
    }
    if (popup.current && !popup.current.closed) {
      popup.current.focus();
      return;
    }
    const child = window.open("", "_blank", "popup,width=920,height=564,resizable=yes");
    if (!child) {
      setProblem(tr("浏览器拦截了独立窗口。请允许此站点弹窗，或点击截图放大。"));
      return;
    }
    child.opener = null;
    document.querySelectorAll('link[rel="stylesheet"],style').forEach((node) => {
      child.document.head.appendChild(node.cloneNode(true));
    });
    child.document.body.style.margin = "0";
    child.addEventListener("pagehide", () => {
      if (child !== popup.current) return;
      popup.current = null;
      setBrowserHost(null);
    }, { once: true });
    popup.current = child;
    setBrowserHost(child);
  };

  const portal = browserHost && !browserHost.closed
    ? createPortal(<ChapterPreviewWindow host={browserHost} image={previewUrl} />, browserHost.document.body)
    : null;
  return { open, problem, portal };
}
