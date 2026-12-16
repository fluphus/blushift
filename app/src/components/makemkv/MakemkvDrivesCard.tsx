import { tr } from "../../i18n/text.ts";
import { formatElapsedMs } from "../../lib/bdrip";
import {
  describeMakemkvCliError,
  makemkvDriveMediaLabel,
  makemkvDriveSummary,
  makemkvDriveVisibleLabel,
} from "../../lib/makemkv-cli";
import type { MakemkvCliDrivesDto } from "../../lib/types";
import { ErrorNote } from "../ErrorNote";
import { MakemkvCopyButton } from "./MakemkvCopyButton";

export interface MakemkvDrivesCardProps {
  result: MakemkvCliDrivesDto | null;
  busy: boolean;
  error: string | null;
  onRefresh: () => void;
  onDismissError: () => void;
}

/**
 * 光驱列表卡片（R79 隐藏 `makemkvcon -r list` → R81 UI）。
 *
 * 只枚举光驱与媒体状态（不读盘片数据）；每条显示盘符/盘位状态/盘名，原始输出放在折叠里可复制。
 * 退出码 0 且无驱动器行 = 空列表，不是错误（如实展示）。
 */
export function MakemkvDrivesCard({
  result,
  busy,
  error,
  onRefresh,
  onDismissError,
}: MakemkvDrivesCardProps) {
  const drives = result?.drives ?? [];
  return (
    <section className="card" aria-label={tr("MakeMKV 光驱列表")}>
      <div className="card-head">
        <h2 className="card-title">{tr("光驱列表")}</h2>
        <div className="card-head-actions">
          <button
            type="button"
            className="btn small"
            onClick={onRefresh}
            disabled={busy}
            title={tr("重新枚举光驱")}
          >
            {busy ? tr("枚举中…") : tr("刷新光驱")}
          </button>
        </div>
      </div>

      {error !== null && (
        <ErrorNote
          title={tr("获取光驱列表失败")}
          message={error}
          hint={describeMakemkvCliError(error)}
          onDismiss={onDismissError}
        />
      )}

      {busy && result === null && (
        <div className="loading-line" role="status">
          {tr("正在枚举光驱（最长约 20 秒）…")}
        </div>
      )}

      {result !== null && (
        <>
          <div className="mkv-drive-summary" role="status">
            <span className="badge neutral">{tr("共 {0} 台光驱", drives.length)}</span>
            <span className="muted">{tr("耗时 {0}", formatElapsedMs(result.elapsedMs))}</span>
            <details style={{ display: "inline-block" }}>
              <summary className="muted">{tr("枚举详情")}</summary>
              <span className="muted">
                {tr("已解析 {0} 行 · 未识别 {1} 行 · 退出码 {2}",
                  result.parsedLines,
                  result.unknownLines,
                  result.exitCode === null ? tr("未知") : result.exitCode,
                )}
              </span>
            </details>
          </div>

          {drives.length === 0 && (
            <div className="empty-state">
              {tr("未检测到光驱。请确认光驱已连接、MakeMKV 已安装。")}
            </div>
          )}

          {drives.length > 0 && (
            <ul className="mkv-drive-list">
              {drives.map((drive) => (
                <li key={`${drive.index}-${drive.raw}`} className="mkv-drive-item">
                  <div className="mkv-drive-head">
                    <span className="badge neutral">#{drive.index}</span>
                    <span className="mkv-drive-letter mono">
                      {drive.driveLetter !== null ? `${drive.driveLetter}:` : drive.devicePath ?? tr("无盘符")}
                    </span>
                    <span className={`badge ${drive.hasDisc ? "ok" : "neutral"}`}>
                      {makemkvDriveMediaLabel(drive)}
                    </span>
                    <span className={`badge ${drive.hasDisc ? "ok" : "warn"}`}>
                      {makemkvDriveVisibleLabel(drive)}
                    </span>
                    <span className="mkv-drive-discname">{drive.discName === "" ? tr("（无盘名）") : drive.discName}</span>
                  </div>
                  <div className="mkv-drive-meta">
                    {tr("驱动器：")}<span className="mono">{drive.driveName === "" ? tr("未知") : drive.driveName}</span>
                  </div>
                  <details className="mkv-drive-raw">
                    <summary>{tr("原始输出")}</summary>
                    <div className="mkv-stream-actions">
                      <MakemkvCopyButton text={drive.raw} label={tr("驱动器 #{0} 的原始输出行", drive.index)} />
                    </div>
                    <pre className="mkv-command-line">{drive.raw}</pre>
                  </details>
                  <div className="mkv-drive-actions">
                    <span className="muted">{tr("复制摘要：")}</span>
                    <MakemkvCopyButton text={makemkvDriveSummary(drive)} label={tr("驱动器 #{0} 摘要", drive.index)} />
                  </div>
                </li>
              ))}
            </ul>
          )}

          {result.unknownLines > 0 && (
            <details className="mkv-unknown-lines">
              <summary>{tr("未解析 {0} 行", result.unknownLines)}</summary>
              <pre className="mkv-command-line">{result.lastUnknown ?? tr("（未提供最后一条未知行）")}</pre>
            </details>
          )}
        </>
      )}
    </section>
  );
}
