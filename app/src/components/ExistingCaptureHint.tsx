import { createContext, useContext, useEffect, useState } from "react";
import { tr } from "../i18n/text.ts";
import { useCaptureHistoryRevision } from "../hooks/useCaptureHistoryRevision";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { captureHistoryCheck } from "../lib/ipc";
import type { CaptureQuery } from "../lib/types";

export const OpenCaptureContext = createContext<((jobId: string) => void) | null>(null);
export const CaptureHintsActive = createContext(true);

export function OpenCaptureButton({ jobId }: { jobId: string }) {
  const { can } = useHostCapabilities();
  const openCapture = useContext(OpenCaptureContext);
  if (!openCapture || !can("capture_history_list") || !can("capture_history_check")) return null;
  return <button type="button" className="btn small ghost"
    onClick={() => openCapture(jobId)}>{tr("查看记录")} ›</button>;
}

/** Advisory only. Changing source or selection hides the previous response immediately. */
export function ExistingCaptureHint({ query }: { query: Exclude<CaptureQuery, { kind: "job" }> }) {
  const { can } = useHostCapabilities();
  const [match, setMatch] = useState<{ key: string; revision: number; destination: string; jobId: string } | null>(null);
  const key = useContext(CaptureHintsActive) && can("capture_history_check") ? JSON.stringify(query) : "";
  const revision = useCaptureHistoryRevision(!!key);
  useEffect(() => {
    if (!key) {
      setMatch(null);
      return;
    }
    let cancelled = false;
    const timer = window.setTimeout(() => {
      void captureHistoryCheck(JSON.parse(key) as CaptureQuery).then((checked) => {
        if (!cancelled) setMatch(checked?.record.destination
          ? { key, revision, destination: checked.record.destination, jobId: checked.record.jobId } : null);
      }).catch(() => { if (!cancelled) setMatch(null); });
    }, 280);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [key, revision]);

  if (!match || match.key !== key || match.revision !== revision) return null;
  return (
    <div className="hint-line existing-capture" role="status" title={match.destination}>
      {query.kind === "cd" ? tr("已有相同曲目布局的抓轨记录") : tr("这些视频已保存过")}
      <span className="muted"> · {match.destination}</span>
      <OpenCaptureButton jobId={match.jobId} />
    </div>
  );
}
