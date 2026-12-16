import { tr } from "../../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { isAbsoluteWindowsPath } from "../../lib/cd";
import { describeMakemkvCliError, parseOptionalInt } from "../../lib/makemkv-cli";
import { makemkvCliRunCancel, makemkvReg, toErrorMessage } from "../../lib/ipc";
import type { MakemkvCliRawResultDto } from "../../lib/types";
import { ErrorNote } from "../ErrorNote";
import { useToast } from "../Toast";
import { RawResultView } from "./RawResultView";
import { RiskConfirmDialog } from "./RiskConfirmDialog";

type RegMode = "key" | "file";

/**
 * 注册码卡片（R79 `makemkv_reg` → R81 UI）。
 *
 * 危险操作（会改变 MakeMKV 注册状态）：执行前强制二次确认；输入内容原样作为**单个参数**
 * 传给 `makemkvcon reg`（不拆分空格、不做额外解释）。应用不替用户注册、
 * 不联网校验注册码；原始输出可能包含注册码，展示时提醒分享前遮蔽。
 */
export function MakemkvRegCard() {
  const toast = useToast();
  const mountedRef = useRef(true);
  const [mode, setMode] = useState<RegMode>("key");
  const [value, setValue] = useState<string>("");
  const [timeoutSec, setTimeoutSec] = useState<string>("60");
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

  const validate = useCallback((): string | null => {
    const trimmed = value.trim();
    if (trimmed === "") {
      return mode === "key"
        ? tr("[MAKEMKV_INVALID_ARGUMENT] 注册码 key 不能为空。")
        : tr("[MAKEMKV_INVALID_ARGUMENT] 注册码文件路径不能为空。");
    }
    if (/[\r\n\0]/.test(value)) {
      return tr("[MAKEMKV_INVALID_ARGUMENT] 注册码/文件路径不能包含换行或 NUL 字符。");
    }
    if (mode === "file" && !isAbsoluteWindowsPath(trimmed)) {
      return tr("[MAKEMKV_INVALID_ARGUMENT] 注册码文件需为完整路径（如 D:\\MakeMKV\\key.txt）。");
    }
    const timeout = parseOptionalInt(timeoutSec, tr("超时（秒）"), 5, 1800);
    if (!timeout.ok) return `[MAKEMKV_INVALID_ARGUMENT] ${timeout.message}`;
    return null;
  }, [mode, value, timeoutSec]);

  const openConfirm = useCallback(() => {
    const message = validate();
    if (message !== null) {
      setFormError(message);
      return;
    }
    setFormError(null);
    setConfirmOpen(true);
  }, [validate]);

  const execute = useCallback(async () => {
    setConfirmOpen(false);
    setRunning(true);
    setError(null);
    setResult(null);
    const timeout = parseOptionalInt(timeoutSec, tr("超时（秒）"), 5, 1800);
    try {
      const dto = await makemkvReg(
        value.trim(),
        true,
        timeout.ok && timeout.value !== null ? timeout.value * 1000 : null,
      );
      if (!mountedRef.current) return;
      setResult(dto);
      toast.push({
        source: "task",
        kind: dto.cancelled || dto.timedOut ? "warn" : dto.exitCode === 0 ? "success" : "warn",
        title:
          dto.cancelled
            ? tr("reg 命令已取消（已捕获输出）")
            : dto.timedOut
              ? tr("reg 命令超时（已捕获输出）")
              : tr("reg 命令已结束"),
        message: tr("退出码 {0} · 耗时 {1}ms", dto.exitCode === null ? tr("未知（已终止）") : dto.exitCode, dto.elapsedMs),
      });
    } catch (runError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(runError));
      toast.pushError(tr("reg 命令启动失败"), runError, describeMakemkvCliError(toErrorMessage(runError)) ?? undefined, "user");
    } finally {
      if (mountedRef.current) setRunning(false);
    }
  }, [value, timeoutSec, toast]);

  const cancelRun = useCallback(async () => {
    setCancelBusy(true);
    try {
      // 运行中的 jobId 前端未知（命令返回前无法预知）：null = 取消当前单槽位命令。
      const cancelled = await makemkvCliRunCancel(null);
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("已请求取消 reg 命令"),
        message: tr("已发送取消请求（任务号 {0}）；已捕获的输出会保留。", cancelled),
      });
    } catch (cancelError) {
      toast.pushError(tr("取消 reg 命令失败"), cancelError, undefined, "user");
    } finally {
      if (mountedRef.current) setCancelBusy(false);
    }
  }, [toast]);

  const preview =
    mode === "key"
      ? tr("makemkvcon64 reg <注册码>（{0}）", value.trim() === "" ? tr("未填写") : tr("已填写"))
      : `makemkvcon64 reg ${value.trim() === "" ? tr("<注册码文件路径>") : value.trim()}`;

  return (
    <section className="card" aria-label={tr("MakeMKV 注册码 reg")}>
      <div className="card-head">
        <h2 className="card-title">{tr("注册码（reg）")}</h2>
        <div className="card-head-actions">
          <span className="badge warn">{tr("更改注册状态")}</span>
        </div>
      </div>

      <p className="mkv-card-desc">
        {tr("把注册码作为单个参数传给 MakeMKV。请使用你拥有的合法注册码。")}
      </p>

      <div className="segmented-control" role="group" aria-label={tr("注册码输入方式")}>
        <button
          type="button"
          aria-pressed={mode === "key"}
          disabled={running}
          onClick={() => setMode("key")}
        >
          {tr("直接输入注册码")}
        </button>
        <button
          type="button"
          aria-pressed={mode === "file"}
          disabled={running}
          onClick={() => setMode("file")}
        >
          {tr("从注册码文件读取")}
        </button>
      </div>

      <div className="mkv-form-grid">
        <label className="cd-field mkv-field-wide" htmlFor="mkv-reg-value">
          <span className="cd-field-label">
            {mode === "key" ? tr("注册码") : tr("注册码文件完整路径")}
          </span>
          <input
            id="mkv-reg-value"
            type="text"
            className="cd-input"
            placeholder={mode === "key" ? tr("例如 T-1234-5678-9012-3456") : tr("例如 D:\\MakeMKV\\key.txt")}
            spellCheck={false}
            autoComplete="off"
            value={value}
            disabled={running}
            onChange={(event) => setValue(event.target.value)}
          />
        </label>
        <label className="cd-field" htmlFor="mkv-reg-timeout">
          <span className="cd-field-label">{tr("超时（秒，5–1800）")}</span>
          <input
            id="mkv-reg-timeout"
            type="number"
            min={5}
            max={1800}
            className="cd-input"
            placeholder={tr("默认 60")}
            value={timeoutSec}
            disabled={running}
            onChange={(event) => setTimeoutSec(event.target.value)}
          />
        </label>
      </div>

      {formError !== null && (
        <ErrorNote
          title={tr("参数校验失败")}
          message={formError}
          hint={tr("修正输入后重试。")}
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
          title={tr("查看将要应用的设置")}
        >
          {running ? tr("执行中…") : tr("应用注册码…")}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => void cancelRun()}
          disabled={!running || cancelBusy}
          title={tr("取消当前 reg 命令")}
        >
          {cancelBusy ? tr("取消中…") : tr("取消运行")}
        </button>
      </div>

      {error !== null && (
        <ErrorNote
          title={tr("reg 命令失败")}
          message={error}
          hint={describeMakemkvCliError(error)}
          onDismiss={() => setError(null)}
        />
      )}

      {result !== null && <RawResultView result={result} />}

      <p className="mkv-card-note">
        {tr("注册状态由 MakeMKV 管理；原始输出可能包含注册码，分享前请遮蔽。")}
      </p>

      {confirmOpen && (
        <RiskConfirmDialog
          title={tr("更改 MakeMKV 注册状态？")}
          confirmLabel={tr("应用注册码")}
          busy={running}
          detail={preview}
          onCancel={() => setConfirmOpen(false)}
          onConfirm={() => void execute()}
        >
          <p className="modal-text">
            {tr("MakeMKV 将使用你提供的注册码或文件更改当前注册状态。")}
          </p>
        </RiskConfirmDialog>
      )}
    </section>
  );
}
