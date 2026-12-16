import { tr } from "../../i18n/text.ts";
import { formatElapsedMs } from "../../lib/bdrip";
import {
  isKnownNormalMakemkvRawNonZeroExit,
  makemkvRawKindLabel,
  makemkvRawOutcomeLabel,
} from "../../lib/makemkv-cli";
import type { MakemkvCliRawResultDto } from "../../lib/types";
import { MakemkvCopyButton } from "./MakemkvCopyButton";

export interface RawResultViewProps {
  result: MakemkvCliRawResultDto;
}

/**
 * f / reg / raw 原样结果展示（R81）。
 *
 * 诚实边界：stdout/stderr 原样展示（后端按行拼接、合计上限 4 MiB，超限只保留前缀）；
 * 前端**不做语义解析/安全过滤**，只给「已截断/未能确认终止」等状态提示与逐段复制。
 */
export function RawResultView({ result }: RawResultViewProps) {
  // R87 W-RawList：`-r list` 的非 0 退出是 MakeMKV 原生行为（stdout 仍有效），展示层降为黄色提示，
  // 但下方仍原样显示真实 exitCode（不篡改、不隐藏）。
  const knownNormalNonZeroExit = isKnownNormalMakemkvRawNonZeroExit(result.argv, result.exitCode);
  const outcomeClass = result.cancelled
    ? "warn"
    : result.timedOut
      ? "warn"
      : knownNormalNonZeroExit
        ? "warn"
        : result.exitCode === 0
          ? "ok"
          : "error";
  const argvText = result.argv.join("\n");
  return (
    <div className="mkv-raw-result" aria-label={tr("原样命令结果")}>
      <div className="mkv-raw-head">
        <span className={`badge ${outcomeClass}`}>{makemkvRawOutcomeLabel(result.outcome)}</span>
        <span className="badge neutral">{makemkvRawKindLabel(result.kind)}</span>
        <span className="mkv-raw-meta">
          {tr("退出码")} <span className="mono">{result.exitCode === null ? tr("未知（已终止）") : result.exitCode}</span>
          {" · "}{tr("耗时")} <span className="mono">{formatElapsedMs(result.elapsedMs)}</span>
        </span>
      </div>

      {(result.truncated || result.killUnconfirmed) && (
        <div className="hint-line">
          {result.truncated && tr("输出超过 4 MiB，只保留了前面的内容（后续输出未捕获）。")}
          {result.truncated && result.killUnconfirmed && " "}
          {result.killUnconfirmed &&
            tr("已请求终止进程但未能确认它已退出：应用会尽力回收残留进程，必要时请到任务管理器确认。")}
        </div>
      )}

      {/* 已知的正常非 0 退出：首屏只给结论，细节放在下方折叠供诊断。 */}
      {knownNormalNonZeroExit && (
        <div className="hint-line" role="note">
          <strong>{tr("该非 0 退出码是 MakeMKV 自身的已知行为：")}</strong>
          {tr("隐藏的 list 命令返回非 0，但输出的驱动器列表仍然有效；应用原样保留退出码与输出，不做篡改。")}
          <details className="mkv-argv-details" style={{ marginTop: 4 }}>
            <summary>{tr("查看详情（诊断）")}</summary>
            <p className="muted">
              {tr("MakeMKV 2.0.0 在 Windows 上执行 makemkvcon64 -r list 也会返回退出码 {0} 和 Invalid command: list，但 DRV: 光驱信息有效。",
                result.exitCode,
              )}
            </p>
          </details>
        </div>
      )}

      <div className="mkv-command-row">
        <div className="mkv-command-label">{tr("实际执行的命令")}</div>
        <MakemkvCopyButton text={result.commandLine} label={tr("单行命令")} />
      </div>
      <pre className="mkv-command-line">{result.commandLine}</pre>
      <details className="mkv-argv-details">
        <summary>{tr("完整参数（{0} 个，每行一个）", result.argv.length)}</summary>
        <div className="mkv-stream-actions">
          <MakemkvCopyButton text={argvText} label={tr("完整参数（每行一个）")} />
          <span className="muted mono">jobId：{result.jobId}</span>
        </div>
        <pre className="mkv-command-line">{argvText}</pre>
      </details>

      <div className="mkv-stream">
        <div className="mkv-stream-head">
          <span>{tr("标准输出")}</span>
          <span className="muted">
            {result.stdout === "" ? tr("（空）") : tr("{0} 字符", result.stdout.length.toLocaleString())}
          </span>
          <MakemkvCopyButton text={result.stdout} label={tr("标准输出原文")} disabled={result.stdout === ""} />
        </div>
        <pre className="mkv-stream-body" aria-label={tr("标准输出原文")}>
          {result.stdout === "" ? tr("（标准输出为空）") : result.stdout}
        </pre>
      </div>

      <div className="mkv-stream">
        <div className="mkv-stream-head">
          <span>{tr("错误输出")}</span>
          <span className="muted">
            {result.stderr === "" ? tr("（空）") : tr("{0} 字符", result.stderr.length.toLocaleString())}
          </span>
          <MakemkvCopyButton text={result.stderr} label={tr("错误输出原文")} disabled={result.stderr === ""} />
        </div>
        <pre className="mkv-stream-body" aria-label={tr("错误输出原文")}>
          {result.stderr === "" ? tr("（错误输出为空）") : result.stderr}
        </pre>
      </div>

      <p className="mkv-raw-note">
        {tr("原始输出原样展示；命令可能包含路径或注册码等敏感信息，分享前请先遮蔽。")}
      </p>
    </div>
  );
}
