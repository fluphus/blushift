import { labels, tr } from "../../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { isAbsoluteWindowsPath } from "../../lib/cd";
import {
  devDeviceLetter,
  describeMakemkvCliError,
  makemkvDriveLetters,
  parseOptionalInt,
} from "../../lib/makemkv-cli";
import {
  dialogPickFile,
  dialogPickFolder,
  makemkvCliRunCancel,
  makemkvFirmwareRun,
  toErrorMessage,
} from "../../lib/ipc";
import type { MakemkvCliDriveDto, MakemkvCliRawResultDto } from "../../lib/types";
import { ErrorNote } from "../ErrorNote";
import { useToast } from "../Toast";
import { RawResultView } from "./RawResultView";
import { RiskConfirmDialog } from "./RiskConfirmDialog";

type FirmwareMode = "list" | "info" | "version" | "tips" | "custom";

const MODE_LABELS: Record<FirmwareMode, string> = labels({
  list: "列出驱动器",
  info: "驱动器 / 固件信息",
  version: "工具版本",
  tips: "提示与技巧",
  custom: "自定义固件子命令",
});

/** 模式按钮文案（比说明短，便于并排显示）。 */
const MODE_BUTTON_LABELS: Record<FirmwareMode, string> = labels({
  list: "列出驱动器",
  info: "驱动器信息",
  version: "工具版本",
  tips: "提示与技巧",
  custom: "自定义子命令",
});

function actionForMode(mode: FirmwareMode, custom: string): string {
  if (mode === "custom") return custom.trim();
  return mode;
}

/** 把文本域按行拆成 argv 元素（空行忽略；不做 shell 拆分）。 */
function splitLines(raw: string): string[] {
  return raw
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line !== "");
}

/** 预览 `f` 的 argv（真实 argv 以 DTO 为准；此预览只用于确认框）。 */
function firmwarePreview(input: {
  drive: string;
  noDrive: boolean;
  verbose: boolean;
  allYes: boolean;
  inputFiles: string[];
  outputDir: string;
  action: string;
  tipsAddr: string;
  extraArgs: string[];
}): string {
  const args: string[] = ["makemkvcon64", "f"];
  if (input.drive.trim() !== "") {
    const letter = devDeviceLetter(input.drive);
    args.push("-d", letter === null ? input.drive.trim() : `${letter}:`);
  }
  if (input.noDrive) args.push("-n");
  if (input.verbose) args.push("-v");
  if (input.allYes) args.push("--all-yes");
  for (const file of input.inputFiles) args.push("-i", file);
  if (input.outputDir.trim() !== "") args.push("-o", input.outputDir.trim());
  const normalized = input.action.trim().replace(/^-+/, "").toLowerCase();
  if (normalized === "list" || normalized === "l") args.push("-l");
  else if (normalized === "info") args.push("--info");
  else if (normalized === "version") args.push("--version");
  else if (normalized === "tips") args.push(input.tipsAddr.trim() === "" ? "--tips" : `--tips=${input.tipsAddr.trim()}`);
  else args.push(input.action.trim());
  args.push(...input.extraArgs);
  return args.join(" ");
}

export interface MakemkvFirmwareCardProps {
  drives: MakemkvCliDriveDto[];
  onGoToDeps?: () => void;
}

/**
 * 固件工具卡片（R79 `makemkv_firmware_run` = 内置 sdftool `f` → R81 UI）。
 *
 * **危险操作**：f 可读取/写入/刷写光驱固件，失败可能导致光驱不可用；本卡片在执行前
 * 执行前核对设备和写入风险并提示「应用不提供固件备份/回滚，恢复由用户与官方工具负责」。
 * 原始 stdout/stderr/exit 原样展示、可复制；超时/取消不 reject（`outcome` 判别）。
 */
export function MakemkvFirmwareCard({ drives, onGoToDeps }: MakemkvFirmwareCardProps) {
  const toast = useToast();
  const mountedRef = useRef(true);
  const driveLetters = makemkvDriveLetters(drives);

  const [driveDraft, setDrive] = useState("");
  const [noDrive, setNoDrive] = useState(false);
  const [mode, setMode] = useState<FirmwareMode>("list");
  const drive = noDrive || mode === "list" ? "" : driveDraft;
  const [customCommand, setCustomCommand] = useState<string>("");
  const [tipsDraft, setTipsAddr] = useState("");
  const tipsAddr = mode === "tips" ? tipsDraft : "";
  const [inputFilesText, setInputFilesText] = useState<string>("");
  const [outputDir, setOutputDir] = useState<string>("");
  const [verbose, setVerbose] = useState(false);
  const [allYes, setAllYes] = useState(false);
  const [extraArgsText, setExtraArgsText] = useState<string>("");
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
  useEffect(() => {
    if (mode !== "list") return;
    // f -l 不接受驱动器目标：切换 list 时透明地清空 drive/-n（避免非法 argv）。
    setDrive("");
    setNoDrive(false);
  }, [mode]);

  const buildPreview = useCallback((): string => {
    const action = actionForMode(mode, customCommand);
    return firmwarePreview({
      drive,
      noDrive,
      verbose,
      allYes,
      inputFiles: splitLines(inputFilesText),
      outputDir,
      action,
      tipsAddr,
      extraArgs: splitLines(extraArgsText),
    });
  }, [mode, customCommand, tipsAddr, drive, noDrive, verbose, allYes, inputFilesText, outputDir, extraArgsText]);

  /** 打开确认框前的客户端校验（语义由后端最终把关）。 */
  const validate = useCallback((): string | null => {
    const action = actionForMode(mode, customCommand);
    if (action === "") {
      return tr("[MAKEMKV_INVALID_ARGUMENT] 命令不能为空，请选择操作或填写 SDF 子命令。");
    }
    // 信息/版本模式必须给出目标驱动器：否则无法给出有意义的信息。
    if ((mode === "info" || mode === "version") && drive.trim() === "" && !noDrive) {
      return tr("[MAKEMKV_INVALID_ARGUMENT] 请选择光驱，或勾选「不指定光驱」。");
    }
    if (tipsAddr.trim() !== "" && /\s/.test(tipsAddr.trim())) {
      return tr("[MAKEMKV_INVALID_ARGUMENT] tipsAddr 不能包含空白。");
    }
    const timeout = parseOptionalInt(timeoutSec, tr("超时（秒）"), 5, 1800);
    if (!timeout.ok) return `[MAKEMKV_INVALID_ARGUMENT] ${timeout.message}`;
    return null;
  }, [mode, customCommand, tipsAddr, drive, noDrive, timeoutSec]);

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
    const action = actionForMode(mode, customCommand);
    try {
      const dto = await makemkvFirmwareRun({
        confirmRisk: true,
        drive: drive.trim() === "" ? null : drive.trim(),
        noDrive,
        command: action,
        tipsAddr: mode === "tips" && tipsAddr.trim() !== "" ? tipsAddr.trim() : null,
        inputFiles: splitLines(inputFilesText),
        outputDir: outputDir.trim() === "" ? null : outputDir.trim(),
        verbose,
        allYes,
        extraArgs: splitLines(extraArgsText),
        timeoutMs: timeout.ok && timeout.value !== null ? timeout.value * 1000 : null,
      });
      if (!mountedRef.current) return;
      setResult(dto);
      toast.push({
        source: "task",
        kind: dto.cancelled || dto.timedOut ? "warn" : "success",
        title: dto.cancelled
          ? tr("固件命令已取消（已捕获输出）")
          : dto.timedOut
            ? tr("固件命令超时（已捕获输出）")
            : tr("固件命令已结束"),
        message: tr("退出码 {0} · 耗时 {1}ms", dto.exitCode === null ? tr("未知（已终止）") : dto.exitCode, dto.elapsedMs),
      });
    } catch (runError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(runError));
      toast.pushError(tr("固件命令启动失败"), runError, describeMakemkvCliError(toErrorMessage(runError)) ?? undefined, "user");
    } finally {
      if (mountedRef.current) setRunning(false);
    }
  }, [
    mode,
    customCommand,
    tipsAddr,
    drive,
    noDrive,
    inputFilesText,
    outputDir,
    verbose,
    allYes,
    extraArgsText,
    timeoutSec,
    toast,
  ]);

  const cancelRun = useCallback(async () => {
    setCancelBusy(true);
    try {
      // 运行中的 jobId 前端未知（命令返回前无法预知）：null = 取消当前单槽位命令。
      const cancelled = await makemkvCliRunCancel(null);
      toast.push({
        source: "user",
        kind: "warn",
        title: tr("已请求取消固件命令"),
        message: tr("已发送取消请求（任务号 {0}）；已捕获的输出会保留。", cancelled),
      });
    } catch (cancelError) {
      toast.pushError(tr("取消固件命令失败"), cancelError, undefined, "user");
    } finally {
      if (mountedRef.current) setCancelBusy(false);
    }
  }, [toast]);

  /**
   * 输出目录「浏览…」：取消 = null（不提示）；只写回输入框，**不自动执行命令**
   * （风险确认与参数校验流程不变）。
   */
  const browseOutputDir = useCallback(async () => {
    const current = outputDir.trim();
    try {
      const picked = await dialogPickFolder({
        title: tr("选择固件工具输出目录"),
        defaultPath: isAbsoluteWindowsPath(current) ? current : null,
      });
      if (picked === null) return;
      setOutputDir(picked);
      if (formError !== null) setFormError(null);
    } catch (error) {
      toast.pushError(
        tr("打开目录选择器失败"),
        error,
        tr("系统选择器不可用，可直接手动输入路径。"),
        "user",
      );
    }
  }, [formError, outputDir, toast]);

  /**
   * 输入文件「添加文件…」：把选中路径追加为文本框新一行（多行手输保留），
   * **不自动执行命令**（风险确认与参数校验流程不变）。
   */
  const appendInputFile = useCallback(async () => {
    try {
      const picked = await dialogPickFile({
        title: tr("选择固件命令输入文件"),
        filters: [
          { name: tr("固件/镜像文件 (*.bin;*.sdf)"), extensions: ["bin", "sdf"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked === null) return;
      setInputFilesText((current) =>
        current.trim() === "" ? picked : `${current.replace(/\s+$/, "")}\n${picked}`,
      );
      if (formError !== null) setFormError(null);
    } catch (error) {
      toast.pushError(
        tr("打开文件选择器失败"),
        error,
        tr("系统选择器不可用，可在文本框中逐行输入路径。"),
        "user",
      );
    }
  }, [formError, toast]);

  const hasFileOptions = Boolean(extraArgsText.trim() || inputFilesText.trim() || outputDir.trim());
  const checkTarget = mode === "custom" || allYes || hasFileOptions;
  return (
    <section className="card" aria-label={tr("MakeMKV 固件工具")}>
      <div className="card-head">
        <h2 className="card-title">{tr("固件工具（MakeMKV 内置）")}</h2>
        {checkTarget && <span className="badge warn">{tr("请核对写入目标")}</span>}
      </div>
      <div className="segmented-control" role="group" aria-label={tr("固件工具动作")}>
        {(["list", "info", "version", "tips", "custom"] as FirmwareMode[]).map((item) => (
          <button
            key={item}
            type="button"
            aria-pressed={mode === item}
            title={MODE_LABELS[item]}
            disabled={running}
            onClick={() => { setFormError(null); setMode(item); }}
          >
            {MODE_BUTTON_LABELS[item]}
          </button>
        ))}
      </div>
      {checkTarget && (
        <p className="mkv-card-desc">
          {tr("刷写固件不可逆，断电或固件不匹配可能导致光驱无法使用。Blushift 不提供备份或回滚。")}
        </p>
      )}

      <div className="mkv-form-grid">
        {mode !== "list" && (
          <div className="cd-field">
            <label className="cd-field-label" htmlFor="mkv-fw-drive">{tr("光驱")}</label>
            <div className="mkv-inline-row">
              <input
                id="mkv-fw-drive"
                type="text"
                className="cd-input"
                placeholder={tr("盘符或设备名，如 F: 或 /dev/sr0")}
                spellCheck={false}
                autoComplete="off"
                value={drive}
                disabled={running || noDrive}
                onChange={(event) => setDrive(event.target.value)}
              />
              {driveLetters.length > 0 && !noDrive && (
                <div className="mkv-drive-quick" role="group" aria-label={tr("固件驱动器快捷选择")}>
                  {driveLetters.map((letter) => (
                    <button
                      key={letter}
                      type="button"
                      className="btn small ghost"
                      title={tr("使用光驱 {0}:", letter)}
                      disabled={running}
                      onClick={() => setDrive(letter)}
                    >
                      {letter}:
                    </button>
                  ))}
                </div>
              )}
            </div>
            <label className="check-row">
              <input
                type="checkbox"
                checked={noDrive}
                disabled={running}
                onChange={(event) => setNoDrive(event.target.checked)}
              />
              {tr("不指定光驱")}
            </label>
          </div>
        )}
        {mode === "custom" && (
          <label className="cd-field" htmlFor="mkv-fw-custom">
            <span className="cd-field-label">{tr("SDF 子命令")}</span>
            <input
              id="mkv-fw-custom"
              type="text"
              className="cd-input"
              placeholder={tr("例如 rawflash / sdf info（原样作为单个参数）")}
              spellCheck={false}
              autoComplete="off"
              value={customCommand}
              disabled={running}
              onChange={(event) => setCustomCommand(event.target.value)}
            />
          </label>
        )}
        {mode === "tips" && (
          <label className="cd-field" htmlFor="mkv-fw-tipsaddr">
            <span className="cd-field-label">{tr("提示数据地址（可选）")}</span>
            <input
              id="mkv-fw-tipsaddr"
              type="text"
              className="cd-input"
              placeholder={tr("留空使用默认地址")}
              spellCheck={false}
              autoComplete="off"
              value={tipsAddr}
              disabled={running}
              onChange={(event) => setTipsAddr(event.target.value)}
            />
          </label>
        )}
        <label className="cd-field" htmlFor="mkv-fw-timeout">
          <span className="cd-field-label">{tr("超时（秒，5–1800）")}</span>
          <input
            id="mkv-fw-timeout"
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
      <details className="mkv-argv-preview">
        <summary>{tr("文件和附加参数{0}", hasFileOptions ? tr("（已设置）") : "")}</summary>
        <div className="mkv-form-grid">
          <div className="cd-field">
            <label className="cd-field-label" htmlFor="mkv-fw-out">
              {tr("输出目录")}
            </label>
            <div className="mkv-inline-row">
              <input
                id="mkv-fw-out"
                type="text"
                className="cd-input"
                placeholder={tr("可选")}
                spellCheck={false}
                autoComplete="off"
                value={outputDir}
                disabled={running}
                style={{ flex: "1 1 200px" }}
                onChange={(event) => setOutputDir(event.target.value)}
              />
              <button
                type="button"
                className="btn small ghost"
                disabled={running}
                title={tr("选择输出目录")}
                onClick={() => void browseOutputDir()}
              >
                {tr("浏览…")}
              </button>
            </div>
          </div>
          <div className="cd-field">
            <label className="cd-field-label" htmlFor="mkv-fw-infiles">
              {tr("输入文件（每行一个）")}
            </label>
            <textarea
              id="mkv-fw-infiles"
              className="cd-input mkv-textarea"
              rows={3}
              placeholder={tr("每行一个路径，例如：\nD:\\firmware\\fw.bin")}
              spellCheck={false}
              value={inputFilesText}
              disabled={running}
              onChange={(event) => setInputFilesText(event.target.value)}
            />
            <div className="actions" style={{ marginTop: 4 }}>
              <button
                type="button"
                className="btn small ghost"
                disabled={running}
                title={tr("添加输入文件")}
                onClick={() => void appendInputFile()}
              >
                {tr("添加文件…")}
              </button>
            </div>
          </div>
          <label className="cd-field mkv-field-wide" htmlFor="mkv-fw-extra">
            <span className="cd-field-label">{tr("追加参数（每行一个）")}</span>
            <textarea
              id="mkv-fw-extra"
              className="cd-input mkv-textarea"
              rows={2}
              placeholder={tr("每行一个参数（无 shell 拆分），例如：\nmain")}
              spellCheck={false}
              value={extraArgsText}
              disabled={running}
              onChange={(event) => setExtraArgsText(event.target.value)}
            />
          </label>
        </div>
      </details>
      <div className="mkv-check-row">
        <label className="check-row">
          <input
            type="checkbox"
            checked={verbose}
            disabled={running}
            onChange={(event) => setVerbose(event.target.checked)}
          />
          <span>{tr("详细输出")}</span>
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={allYes}
            disabled={running}
            onChange={(event) => setAllYes(event.target.checked)}
          />
          <span>{tr("自动同意工具的所有提示")}</span>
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
        <pre className="mkv-command-line">{buildPreview()}</pre>
      </details>

      <div className="actions mkv-run-actions">
        <button
          type="button"
          className={checkTarget ? "btn danger" : "btn"}
          onClick={openConfirm}
          disabled={running}
          title={checkTarget ? tr("核对目标光驱和即将执行的命令") : tr("查看查询命令")}
        >
          {running ? tr("执行中…") : checkTarget ? tr("检查固件命令…") : MODE_BUTTON_LABELS[mode] + "…"}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => void cancelRun()}
          disabled={!running || cancelBusy}
          title={tr("取消当前固件命令")}
        >
          {cancelBusy ? tr("取消中…") : tr("取消运行")}
        </button>
        {drives.length === 0 && (
          <span className="muted">{tr("未检测到光驱；可先用「列出驱动器」。")}</span>
        )}
      </div>

      {error !== null && (
        <ErrorNote
          title={tr("固件命令失败")}
          message={error}
          hint={describeMakemkvCliError(error)}
          onDismiss={() => setError(null)}
        />
      )}

      {result !== null && <RawResultView result={result} />}

      <p className="mkv-card-note">
        {tr("原始输出原样返回；刷写前建议先用「列出驱动器」与「驱动器信息」确认型号与固件版本。")}
      </p>

      {onGoToDeps !== undefined && (
        <div className="mkv-card-links">
          <button type="button" className="btn small ghost" onClick={onGoToDeps}>
            {tr("确认 MakeMKV 安装状态")}
          </button>
        </div>
      )}

      {confirmOpen && (
        <RiskConfirmDialog
          title={MODE_LABELS[mode]}
          acknowledgement={checkTarget
            ? tr("我已核对目标光驱、文件和命令参数。")
            : undefined}
          confirmLabel={checkTarget ? tr("执行固件命令") : MODE_BUTTON_LABELS[mode]}
          busy={running}
          detail={buildPreview()}
          onCancel={() => setConfirmOpen(false)}
          onConfirm={() => void execute()}
        >
          <p className="modal-text">
            {checkTarget
              ? tr("请核对下方命令。刷写可能损坏光驱，取消无法撤销已写入的部分。")
              : tr("MakeMKV 将执行以下查询，期间可能访问光驱。")}
          </p>
        </RiskConfirmDialog>
      )}
    </section>
  );
}
