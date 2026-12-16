import { tr } from "../../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  describeMakemkvCliError,
  isKnownNormalMakemkvRawNonZeroExit,
  parseOptionalInt,
} from "../../lib/makemkv-cli";
import { makemkvCliRunCancel, makemkvRaw, toErrorMessage } from "../../lib/ipc";
import type { MakemkvCliRawResultDto } from "../../lib/types";
import { ErrorNote } from "../ErrorNote";
import { useToast } from "../Toast";
import { RawResultView } from "./RawResultView";
import { RiskConfirmDialog } from "./RiskConfirmDialog";

const RAW_ARGS_STORAGE_KEY = "blushift.makemkv.raw.args";

const PRESETS: ReadonlyArray<{ id: string; label: string; args: string }> = [
  { id: "list", get label() { return tr("-r list（驱动器列表）"); }, args: "-r\nlist" },
  { id: "scan", get label() { return tr("-r --cache=1 info disc:9999（扫描全部盘位）"); }, args: "-r\n--cache=1\ninfo\ndisc:9999" },
  { id: "disc", label: "-r --noscan info disc:0", args: "-r\n--noscan\ninfo\ndisc:0" },
  {
    id: "iso",
    get label() { return tr("info 本地 ISO 镜像"); },
    args: "-r\ninfo\niso:D:\\images\\disc.iso",
  },
  {
    id: "mkv",
    get label() { return tr("mkv disc:0 all 到输出目录"); },
    args: "-r\n--minlength=0\nmkv\ndisc:0\nall\nD:\\Rips",
  },
  {
    id: "backup",
    get label() { return tr("backup disc:0 到备份目录（--decrypt）"); },
    args: "-r\n--decrypt\nbackup\ndisc:0\nD:\\Backups\\disc1",
  },
];

const FULL_SWITCH_EXAMPLE = [
  "-r",
  "--messages=-stdout",
  "--progress=-same",
  "--noscan",
  "--cache=128",
  "--minlength=0",
  "--directio=false",
  "--upnp=false",
  "--bindip=192.168.1.102",
  "--bindport=51000",
  "--debug",
  "info",
  "disc:9999",
].join("\n");

/** 把文本域按行拆成 argv 元素（空行忽略；**不做 shell 拆分/引号解析**）。 */
function splitLines(raw: string): string[] {
  return raw
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line !== "");
}

function readPersistedArgs(): string {
  try {
    return window.localStorage.getItem(RAW_ARGS_STORAGE_KEY) ?? "";
  } catch {
    return "";
  }
}

function persistArgs(value: string) {
  try {
    window.localStorage.setItem(RAW_ARGS_STORAGE_KEY, value);
  } catch {
    // localStorage 不可用不影响执行。
  }
}

/**
 * 专家原始命令卡片（R79 `makemkv_raw` → R81 UI）。
 *
 * 直接执行 `makemkvcon <args...>`：固定程序、每行一个参数（不做 shell 拆分）。
 * 危险操作（任意命令，含写盘/注册/抓取）：执行前强制二次确认。参数限制与后端一致：
 * 非空数组、≤256 个、每个非空且 ≤8 KiB、无 NUL/换行。
 */
export function MakemkvRawCard() {
  const toast = useToast();
  const mountedRef = useRef(true);
  const [argsText, setArgsText] = useState<string>(() => readPersistedArgs());
  const presetId = PRESETS.find(({ args }) => args === argsText)?.id ?? "";
  const [timeoutSec, setTimeoutSec] = useState<string>("120");
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const [cancelBusy, setCancelBusy] = useState(false);
  const [result, setResult] = useState<MakemkvCliRawResultDto | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const buildArgs = useCallback((): { ok: true; args: string[] } | { ok: false; message: string } => {
    if (argsText.includes("\0")) {
      return { ok: false, message: tr("[MAKEMKV_INVALID_ARGUMENT] 参数不能包含 NUL 字符。") };
    }
    const args = splitLines(argsText);
    if (!args.some((arg) => arg !== "")) {
      return { ok: false, message: tr("[MAKEMKV_INVALID_ARGUMENT] 参数不能为空：每行一个参数（不含空行）。") };
    }
    if (args.length > 256) {
      return { ok: false, message: tr("[MAKEMKV_INVALID_ARGUMENT] 参数最多 256 个（当前超过）。") };
    }
    const tooLong = args.find((arg) => arg.length > 8192);
    if (tooLong !== undefined) {
      return {
        ok: false,
        message: tr("[MAKEMKV_INVALID_ARGUMENT] 单个参数不能超过 8 KiB（收到 {0} 字符）。", tooLong.length),
      };
    }
    const timeout = parseOptionalInt(timeoutSec, tr("超时（秒）"), 1, 1800);
    if (!timeout.ok) return { ok: false, message: `[MAKEMKV_INVALID_ARGUMENT] ${timeout.message}` };
    return { ok: true, args };
  }, [argsText, timeoutSec]);

  const openConfirm = useCallback(() => {
    const built = buildArgs();
    if (!built.ok) {
      setFormError(built.message);
      return;
    }
    setFormError(null);
    setConfirmOpen(true);
  }, [buildArgs]);

  const execute = useCallback(async () => {
    const built = buildArgs();
    if (!built.ok) {
      setConfirmOpen(false);
      setFormError(built.message);
      return;
    }
    setConfirmOpen(false);
    setRunning(true);
    setError(null);
    setResult(null);
    persistArgs(argsText);
    const timeout = parseOptionalInt(timeoutSec, tr("超时（秒）"), 1, 1800);
    try {
      const dto = await makemkvRaw(
        built.args,
        true,
        timeout.ok && timeout.value !== null ? timeout.value * 1000 : null,
      );
      if (!mountedRef.current) return;
      setResult(dto);
      // R87 W-RawList：`-r list` 的非 0 退出是 MakeMKV 原生行为；toast 里注明，但不改原始 exitCode。
      const knownNormalNonZeroExit = isKnownNormalMakemkvRawNonZeroExit(built.args, dto.exitCode);
      toast.push({
        source: "task",
        kind: dto.cancelled || dto.timedOut ? "warn" : dto.exitCode === 0 ? "success" : "warn",
        title:
          dto.cancelled
            ? tr("原始命令已取消（已捕获输出）")
            : dto.timedOut
              ? tr("原始命令超时（已捕获输出）")
              : tr("原始命令已结束"),
        message: tr("退出码 {0} · 耗时 {1}ms{2}", dto.exitCode === null ? tr("未知（已终止）") : dto.exitCode, dto.elapsedMs, knownNormalNonZeroExit
            ? tr("（list 返回非 0 是 MakeMKV 自身行为；列表仍有效）")
            : ""),
      });
    } catch (runError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(runError));
      toast.pushError(
        tr("原始命令启动失败"),
        runError,
        describeMakemkvCliError(toErrorMessage(runError)) ?? undefined,
        "user",
      );
    } finally {
      if (mountedRef.current) setRunning(false);
    }
  }, [argsText, buildArgs, timeoutSec, toast]);

  const cancelRun = useCallback(async () => {
    setCancelBusy(true);
    try {
      // 运行中的 jobId 前端未知（命令返回前无法预知）：null = 取消当前单槽位命令。
      await makemkvCliRunCancel(null);
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("已请求取消原始命令"),
        message: tr("已发送取消请求；已捕获的输出会保留。"),
      });
    } catch (cancelError) {
      toast.pushError(tr("取消原始命令失败"), cancelError, undefined, "user");
    } finally {
      if (mountedRef.current) setCancelBusy(false);
    }
  }, [toast]);

  const previewBuild = buildArgs();
  const preview = previewBuild.ok
    ? ["makemkvcon64", ...previewBuild.args].join(" ")
    : tr("（参数尚未通过校验）");

  return (
    <section className="card" aria-label={tr("MakeMKV 专家原始命令")}>
      <div className="card-head">
        <h2 className="card-title">{tr("专家原始命令（raw）")}</h2>
        <div className="card-head-actions">
          <span className="badge warn">{tr("可更改设备或文件")}</span>
        </div>
      </div>

      <p className="mkv-card-desc">
        {tr("直接执行")} <span className="mono">makemkvcon</span> {tr("参数，可选任意命令；参数逐行原样传递， 不经过 shell。原始命令不申请光驱占用，可能与其它任务冲突。")}
      </p>

      <div className="mkv-preset-row">
        <label className="cd-field" htmlFor="mkv-raw-preset">
          <span className="cd-field-label">{tr("示例")}</span>
          <select
            id="mkv-raw-preset"
            className="cd-select"
            value={presetId}
            disabled={running}
            onChange={(event) => {
              const preset = PRESETS.find((item) => item.id === event.currentTarget.value);
              if (preset !== undefined) setArgsText(preset.args);
            }}
          >
            <option value="" disabled>{tr("— 选择示例 —")}</option>
            {PRESETS.map((preset) => (
              <option key={preset.id} value={preset.id}>
                {preset.label}
              </option>
            ))}
          </select>
        </label>
        <label className="cd-field" htmlFor="mkv-raw-timeout">
          <span className="cd-field-label">{tr("超时（秒，1–1800）")}</span>
          <input
            id="mkv-raw-timeout"
            type="number"
            min={1}
            max={1800}
            className="cd-input"
            placeholder={tr("默认 120")}
            value={timeoutSec}
            disabled={running}
            onChange={(event) => setTimeoutSec(event.target.value)}
          />
        </label>
      </div>

      <label className="cd-field mkv-field-wide" htmlFor="mkv-raw-args">
        <span className="cd-field-label">
          {tr("参数（每行一个，最多 256 个）")}
        </span>
        <textarea
          id="mkv-raw-args"
          className="cd-input mkv-textarea mkv-textarea-raw"
          rows={8}
          spellCheck={false}
          placeholder={FULL_SWITCH_EXAMPLE}
          value={argsText}
          disabled={running}
          onChange={(event) => setArgsText(event.target.value)}
        />
      </label>

      <details className="mkv-argv-preview">
        <summary>{tr("全开关示例")}</summary>
        <pre className="mkv-command-line">{FULL_SWITCH_EXAMPLE}</pre>
      </details>

      {formError !== null && (
        <ErrorNote
          title={tr("参数校验失败")}
          message={formError}
          hint={tr("每行一个参数。")}
          onDismiss={() => setFormError(null)}
        />
      )}

      <details className="mkv-argv-preview">
        <summary>{tr("预计命令")}</summary>
        <pre className="mkv-command-line">{preview}</pre>
      </details>

      <div className="actions mkv-run-actions">
        <button
          type="button"
          className="btn danger"
          onClick={openConfirm}
          disabled={running}
          title={tr("核对命令和目标设备")}
        >
          {running ? tr("执行中…") : tr("检查原始命令…")}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => void cancelRun()}
          disabled={!running || cancelBusy}
          title={tr("取消当前原始命令")}
        >
          {cancelBusy ? tr("取消中…") : tr("取消运行")}
        </button>
      </div>

      {error !== null && (
        <ErrorNote
          title={tr("原始命令失败")}
          message={error}
          hint={describeMakemkvCliError(error)}
          onDismiss={() => setError(null)}
        />
      )}

      {result !== null && <RawResultView result={result} />}

      <p className="mkv-card-note">
        {tr("超时或取消会保留已捕获输出；写盘 / 抓取命令可能长时间占用光驱。")}
      </p>

      {confirmOpen && (
        <RiskConfirmDialog
          title={tr("执行 MakeMKV 原始命令？")}
          acknowledgement={tr("我已核对命令和目标设备。")}
          confirmLabel={tr("执行原始命令")}
          busy={running}
          detail={preview}
          onCancel={() => setConfirmOpen(false)}
          onConfirm={() => void execute()}
        >
          <p className="modal-text">
            {tr("参数按行传给 MakeMKV。命令可能写入文件或更改光驱设置，也可能与正在使用光驱的任务冲突。")}
          </p>
        </RiskConfirmDialog>
      )}
    </section>
  );
}
