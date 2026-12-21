import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { notifyCaptureHistoryChanged, useCaptureHistoryRevision } from "../hooks/useCaptureHistoryRevision";
import { tr } from "../i18n/text.ts";
import { uiLanguage } from "../i18n/locale.ts";
import { useHostCapabilities } from "../lib/hostCapabilities";
import {
  captureHistoryCheck, captureHistoryForget, captureHistoryList,
  dialogPickFile, openOutputDir, toErrorMessage,
} from "../lib/ipc";
import { captureMode, captureName, captureStatus, datedCapture, fileName, restoredTargets, resumeVideos } from "../lib/captureHistory";
import { isLocalChapterMkv } from "../lib/chapterOcr";
import { guideTitle } from "../lib/discGuide";
import { setLocalMediaSource } from "../lib/localMediaSource";
import type { CaptureOutput, CaptureRecord, CheckedCapture } from "../lib/types";
import { ChapterDraftScope } from "./ChapterDraftScope";
import { ChapterOcrCard } from "./ChapterOcrCard";
import { MkvSplitCard } from "./MkvSplitCard";
import { DiscMetadata } from "./DiscMetadata";
import { ExternalPlayActions, isExternalPlayablePath } from "./ExternalPlayActions";
import { useToast } from "./Toast";
import "./CaptureHistoryPanel.css";

type Detail = { record: CaptureRecord | null; files: CaptureOutput[]; available: boolean[] };
type Editor = "names" | "split";
const noSelection = new Set<number>();

function FileTools({ file, current, open, onActivity, keyword }: {
  file: CaptureOutput;
  current: Editor | null;
  open: (editor: Editor | null) => void;
  onActivity: (busy: boolean) => void;
  keyword: string;
}) {
  const { features, can, isWebUi, smbBaseUrl } = useHostCapabilities();
  const toast = useToast();
  const [opened, setOpened] = useState<Set<Editor>>(new Set());
  useEffect(() => {
    if (current) setOpened((previous) => previous.has(current) ? previous : new Set([...previous, current]));
  }, [current]);
  const shared = {
    source: file.path, sourceScope: file.path, sourceReason: null,
    mkvPath: file.path, mkvFileName: fileName(file.path),
    guideMatch: file.metadata, titles: null, selected: noSelection, busy: false,
    onNotify: (kind: "success" | "warn" | "error", title: string, message: string) =>
      toast.push({ source: "task", kind, title, message }),
    onClose: () => open(null),
  };
  return (
    <div className="history-file">
      <div className="history-line">
        <div className="history-name" title={file.path}>
          <strong>{guideTitle(file.metadata) || fileName(file.path)}</strong>
          {guideTitle(file.metadata) && <span className="muted">{fileName(file.path)}</span>}
        </div>
        {features.chapterTools && can("chapter_scan") && (
          <button type="button" className="btn small ghost" aria-expanded={current === "names"}
            onClick={() => open(current === "names" ? null : "names")}>{tr("章节命名")}</button>
        )}
        {features.mkvSplit && can("chapter_scan") && (
          <button type="button" className="btn small ghost" aria-expanded={current === "split"}
            onClick={() => open(current === "split" ? null : "split")}>{tr("无损拆分")}</button>
        )}
        {(isWebUi || smbBaseUrl.trim()) && <ExternalPlayActions compact path={file.path} />}
      </div>
      <ChapterDraftScope onActivity={onActivity}>
        {(opened.has("names") || current === "names") && (
          <div hidden={current !== "names"}>
            <ChapterOcrCard {...shared} onPlayMenu={null} menuPlayBusy={false} />
          </div>
        )}
        {(opened.has("split") || current === "split") && (
          <div hidden={current !== "split"}>
            <MkvSplitCard {...shared} keywordPrefill={keyword} />
          </div>
        )}
      </ChapterDraftScope>
    </div>
  );
}

function detailsFrom(checked: CheckedCapture): Detail {
  return { record: checked.record, files: resumeVideos(checked), available: checked.available };
}

function CaptureDetail({ detail, onBack, onMedia, onForget, onSwitch, onDismiss }: {
  onSwitch?: () => void;
  onDismiss?: () => void;
  detail: Detail;
  onBack: () => void;
  onMedia: () => void;
  onForget: (jobId: string) => Promise<void>;
}) {
  const { files, record } = detail;
  const { isWebUi, can, smbBaseUrl } = useHostCapabilities();
  const [editor, setEditor] = useState<{ path: string; kind: Editor } | null>(null);
  const [busy, setBusy] = useState(false);
  const [confirm, setConfirm] = useState(false);
  const [error, setError] = useState("");
  const [copied, setCopied] = useState(false);
  const [working, setWorking] = useState(new Set<string>());
  const refs = useRef(new Map<string, HTMLDivElement>());
  const keyword = (record?.name || record?.edition?.name || "").replace(/\s+\(\d{4}\)$/, "");
  const targets = useMemo(() => restoredTargets(files, record), [files, record]);
  const destination = record?.destination;
  const locked = busy || working.size > 0;
  const report = useCallback((path: string, active: boolean) => {
    setWorking((prev) => {
      if (prev.has(path) === active) return prev;
      const next = new Set(prev);
      if (active) next.add(path); else next.delete(path);
      return next;
    });
  }, []);

  async function act(action: () => Promise<unknown>) {
    if (busy) return;
    setBusy(true);
    setError("");
    try { await action(); }
    catch (err) { setError(toErrorMessage(err)); }
    finally { setBusy(false); }
  }

  return (
    <>
      <header className="history-line history-heading">
        <button type="button" className="btn ghost small" onClick={onBack} disabled={locked}>‹ {tr("抓取记录")}</button>
        <h2>{record ? captureName(record) : fileName(files[0].path)}</h2>
      </header>
      {onSwitch && <div className="history-line hint-line" role="status">
        <span>{tr("切换记录将关闭当前详情，未保存的编辑会丢失。")}</span>
        <button className="btn small" type="button" disabled={locked} onClick={onSwitch}>{tr("切换记录")}</button>
        <button className="btn small ghost" type="button" onClick={onDismiss}>{tr("取消")}</button>
      </div>}
      {record && <p className="muted history-path">{[captureMode(record), record.drive, captureStatus(record),
        datedCapture(record.finishedAt, uiLanguage()), record.errorCode].filter(Boolean).join(" · ")}</p>}
      {destination && <div className="history-line history-location">
        <span className="history-path">{destination}</span>
        {record.mode === "backup" && record.outcome === "success" && (
          <button type="button" className="btn small" onClick={() => {
            setLocalMediaSource(/\.iso$/i.test(destination) ? "iso" : "bdmv", destination);
            onMedia();
          }}>{tr("作为本地媒体打开")}</button>
        )}
        {!isWebUi && can("open_output_dir") && <button type="button" className="btn small ghost" disabled={busy}
          onClick={() => void act(() => openOutputDir(destination))}>{tr("打开目录")}</button>}
        <button type="button" className="btn small ghost" disabled={busy}
          onClick={() => void act(async () => {
            await navigator.clipboard.writeText(destination);
            setCopied(true);
          })}>{copied ? tr("已复制") : tr("复制路径")}</button>
      </div>}
      {record?.mode === "mkv" && files.length < record.files.length &&
        <p role="status" className="hint-line">{tr("部分文件已移动、修改或不可用。可用「打开 MKV」重新选择。")}</p>}
      {record?.mode === "cd" && record.files.map((item, i) =>
        <div className="history-line history-file" key={i}>
          <span className="history-path">{fileName(item.path)}</span>
          {detail.available[i] !== true ? <span className="muted">{tr("文件已移动、修改或不可用")}</span>
            : (isWebUi || smbBaseUrl.trim()) && isExternalPlayablePath(item.path) &&
            <ExternalPlayActions compact path={item.path} />}
        </div>)}
      {files.map((file) => (
        <div key={file.path} ref={(node) => {
          if (node) refs.current.set(file.path, node); else refs.current.delete(file.path);
        }}>
          <FileTools file={file} current={editor?.path === file.path ? editor.kind : null}
            open={(kind) => setEditor(kind ? { path: file.path, kind } : null)} keyword={keyword}
            onActivity={(active) => report(file.path, active)} />
        </div>
      ))}
      {!!files.length && <DiscMetadata targets={targets} jobId={record?.jobId} keyword={keyword} disabled={locked}
        catalogName={record?.edition?.name} onSplit={(path) => {
          setEditor({ path, kind: "split" });
          requestAnimationFrame(() => refs.current.get(path)?.scrollIntoView({ block: "start" }));
        }} />}
      {error && <p className="hint-line" role="alert">{error}</p>}
      {record && can("capture_history_forget") && <footer className="history-line history-actions">
        {confirm && <span>{tr("仅移除这条记录，保留全部文件。")}</span>}
        {confirm && <button type="button" className="btn small ghost" onClick={() => setConfirm(false)}
          disabled={busy}>{tr("取消")}</button>}
        <button type="button" className="btn small ghost" disabled={locked}
          onClick={() => isWebUi || confirm ? void act(() => onForget(record.jobId)) : setConfirm(true)}>
          {confirm ? tr("确认移除") : tr("移除记录")}
        </button>
      </footer>}
    </>
  );
}

export function CaptureHistoryPanel({ active, onMedia, requestedJobId, onRequestHandled }: {
  active: boolean;
  onMedia: () => void;
  requestedJobId?: string | null;
  onRequestHandled?: () => void;
}) {
  const { can, features, isWebUi } = useHostCapabilities();
  const [rows, setRows] = useState<CaptureRecord[]>([]);
  const [detail, setDetail] = useState<Detail | null>(null);
  const [error, setError] = useState("");
  const [openError, setOpenError] = useState("");
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [manual, setManual] = useState(false);
  const [path, setPath] = useState("");
  const [filter, setFilter] = useState("");
  const requestId = useRef(0);
  const opening = useRef(false);
  const allowed = can("capture_history_list");
  const revision = useCaptureHistoryRevision(active && allowed && !detail && !requestedJobId && !busy);
  const refresh = useCallback(async () => {
    const id = ++requestId.current;
    setLoading(true);
    setError("");
    try {
      const next = await captureHistoryList();
      if (requestId.current === id) setRows(next);
    } catch (err) {
      if (requestId.current === id) setError(toErrorMessage(err));
    } finally {
      if (requestId.current === id) setLoading(false);
    }
  }, []);
  useEffect(() => {
    if (active && !detail && !requestedJobId && !busy && !opening.current && allowed) void refresh();
    return () => { requestId.current++; };
  }, [active, detail, allowed, refresh, requestedJobId, revision, busy]);

  const open = useCallback(async (jobId?: string) => {
    if (opening.current) return;
    opening.current = true;
    requestId.current++;
    setLoading(false);
    setBusy(true);
    setError("");
    setOpenError("");
    try {
      if (jobId) {
        const checked = await captureHistoryCheck({ kind: "job", jobId });
        if (!checked) {
          notifyCaptureHistoryChanged();
          throw new Error(tr("这条记录已移除，请刷新。"));
        }
        setDetail(detailsFrom(checked));
      } else {
        const picked = manual ? path.trim() : await dialogPickFile({
          title: tr("打开 MKV"), filters: [{ name: "Matroska", extensions: ["mkv"] }],
        });
        if (!picked) return;
        if (!isLocalChapterMkv(picked)) throw new Error(tr("请填写 MKV 文件的绝对路径。"));
        setDetail({ record: null, available: [true], files: [{
          path: picked, metadata: null, mpls: null, titleId: null, sizeBytes: null, modifiedMs: null,
        }] });
        setManual(false);
      }
    } catch (err) {
      if (!jobId) setManual(true);
      setOpenError(toErrorMessage(err));
    } finally {
      opening.current = false;
      setBusy(false);
    }
  }, [manual, path]);

  // A duplicate hint can refer to a different file. Keep the open editor and
  // its draft mounted until the user explicitly switches to the new receipt.
  useEffect(() => {
    if (!active || !requestedJobId || busy || !allowed || !can("capture_history_check")) return;
    if (detail && detail.record?.jobId !== requestedJobId) return;
    onRequestHandled?.();
    if (!detail) void open(requestedJobId);
  }, [active, requestedJobId, busy, allowed, can, detail, open, onRequestHandled]);

  const visible = rows.filter((r) => [captureName(r), r.destination, r.drive, captureMode(r),
    ...r.files.map((file) => file.path)].join(" ").toLocaleLowerCase().includes(filter.trim().toLocaleLowerCase()));
  return (
    <section className="panel history-page" aria-label={tr("抓取记录")}>
      {detail ? <CaptureDetail detail={detail} onBack={() => { onRequestHandled?.(); setDetail(null); }} onMedia={onMedia}
        onSwitch={requestedJobId && detail.record?.jobId !== requestedJobId ? () => setDetail(null) : undefined}
        onDismiss={onRequestHandled}
        onForget={async (jobId) => {
          await captureHistoryForget(jobId);
          notifyCaptureHistoryChanged();
          onRequestHandled?.();
          setRows((prev) => prev.filter((r) => r.jobId !== jobId));
          setDetail(null);
        }} /> : (
        <>
          <header className="history-heading history-line">
            <h2>{tr("抓取记录")}</h2>
            {can("chapter_scan") && <button type="button" className="btn small" disabled={busy}
              onClick={() => isWebUi || !features.nativeDialog || !can("dialog_pick_file") || manual
                ? setManual(!manual) : void open()}>{tr("打开 MKV")}</button>}
            <button type="button" className="btn small ghost" onClick={() => { setOpenError(""); void refresh(); }}
              disabled={busy || loading || !allowed}>{loading ? tr("刷新中…") : tr("刷新")}</button>
          </header>
          {manual && <form className="history-line history-location" onSubmit={(e) => { e.preventDefault(); void open(); }}>
            <input className="bs-text-input" value={path} spellCheck={false} aria-label={tr("MKV 文件路径")}
              onChange={(e) => setPath(e.target.value)} placeholder={isWebUi ? tr("服务器上的 MKV 绝对路径") : tr("MKV 文件路径")} />
            <button type="submit" className="btn small" disabled={!path.trim() || busy}>{tr("打开")}</button>
          </form>}
          {(openError || error) && <p role="alert" className="hint-line">{openError || error}</p>}
          {(rows.length > 5 || filter) && <input type="search" className="bs-text-input history-search"
            aria-label={tr("搜索抓取记录")} placeholder={tr("搜索抓取记录")} value={filter} onChange={(e) => setFilter(e.target.value)} />}
          {!loading && !error && !openError && !visible.length && <p className="muted">
            {!allowed ? tr("当前无法读取抓取记录。") : rows.length
              ? tr("没有匹配的记录") : tr("完成抓取后可在这里继续整理。也可以直接打开已有 MKV。")}
          </p>}
          <div className="history-list" aria-busy={loading || busy}>
            {visible.map((row) => (
              <button key={row.jobId} type="button" className="history-entry" disabled={busy}
                onClick={() => void open(row.jobId)}>
                <span className="history-name">
                  <strong>{captureName(row)}</strong>
                  <span className="muted">{[captureMode(row), row.drive, datedCapture(row.finishedAt, uiLanguage())].filter(Boolean).join(" · ")}</span>
                </span>
                <span data-outcome={row.outcome}>{captureStatus(row)}</span>
                <span aria-hidden="true">›</span>
              </button>
            ))}
          </div>
        </>
      )}
    </section>
  );
}
