import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { isAbsoluteWindowsPath } from "../lib/cd";
import { formatTime } from "../lib/format";
import {
  dialogPickFile,
  dialogPickFolder,
  mpvCustomImportConfig,
  mpvCustomSettingsGet,
  mpvCustomSettingsSet,
  mpvCustomSmokeTest,
  toErrorMessage,
} from "../lib/ipc";
import type { MpvConfigImportResultDto } from "../lib/ipc";
import type {
  MpvCustomSettings,
  MpvCustomSettingsResultDto,
  MpvCustomSmokeResultDto,
  MpvEffectivePlanDto,
} from "../lib/types";
import { ErrorNote } from "./ErrorNote";
import { useToast } from "./Toast";
import { MakemkvCopyButton } from "./makemkv/MakemkvCopyButton";

/** 产品默认设置：完全使用随包 mpv（「恢复默认」的目标值）。 */
const DEFAULT_SETTINGS: MpvCustomSettings = {
  useCustomMpv: false,
  mpvPath: "",
  mpvConfigDir: "",
  mpvExtraArgs: [],
};

interface SettingsForm {
  useCustomMpv: boolean;
  mpvPath: string;
  mpvConfigDir: string;
  /** 附加参数：每行一个 `--选项[=值]`（UI 文本 → `mpvExtraArgs: string[]`）。 */
  extraArgsText: string;
}

const EMPTY_FORM: SettingsForm = {
  useCustomMpv: false,
  mpvPath: "",
  mpvConfigDir: "",
  extraArgsText: "",
};

function formFromSettings(settings: MpvCustomSettings): SettingsForm {
  return {
    useCustomMpv: settings.useCustomMpv,
    mpvPath: settings.mpvPath,
    mpvConfigDir: settings.mpvConfigDir,
    extraArgsText: settings.mpvExtraArgs.join("\n"),
  };
}

type BuildResult =
  | { ok: true; settings: MpvCustomSettings }
  | { ok: false; message: string };

/**
 * 表单 → DTO（严格客户端校验；语义仍由后端 `[MPV_CUSTOM_INVALID]` 最终把关）。
 *
 * 路径语法（绝对路径/文件名/相对路径）由后端校验，这里只做能提前给出友好提示的空值检查。
 */
function buildSettings(form: SettingsForm): BuildResult {
  const mpvPath = form.mpvPath.trim();
  const mpvConfigDir = form.mpvConfigDir.trim();
  const mpvExtraArgs = form.extraArgsText
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "");
  if (form.useCustomMpv && mpvPath === "") {
    return {
      ok: false,
      message:
        tr("启用自定义 mpv 时请填写 mpv.exe 的完整路径；否则请关闭开关以使用随包 mpv。"),
    };
  }
  if (mpvExtraArgs.length > 16) {
    return { ok: false, message: tr("附加参数过多（{0} 行，最多 16 行）。", mpvExtraArgs.length) };
  }
  return {
    ok: true,
    settings: {
      useCustomMpv: form.useCustomMpv,
      mpvPath,
      mpvConfigDir,
      mpvExtraArgs,
    },
  };
}

/** 冒烟报告 → 可复制的完整文本（错误/建议原样，便于反馈）。 */
function smokeReportText(smoke: MpvCustomSmokeResultDto): string {
  const lines = [
    tr("mpv 兼容性检查：{0}", smoke.passed ? tr("通过") : tr("未通过")),
    tr("被测路径：{0}", smoke.exePath),
    tr("版本：{0}", smoke.version ?? tr("（未解析出）")),
    tr("摘要：{0}", smoke.summary),
    "",
    tr("检查项："),
    ...smoke.report.checks.map(
      (check) =>
        `- [${check.ok ? tr("通过") : check.severity === "hard" ? tr("严重失败") : tr("警告")}] ${check.title}：${check.detail}`,
    ),
  ];
  if (smoke.report.hardFailures.length > 0) {
    lines.push("", tr("严重失败："));
    lines.push(...smoke.report.hardFailures.map((line) => `- ${line}`));
  }
  if (smoke.report.warnings.length > 0) {
    lines.push("", tr("警告："));
    lines.push(...smoke.report.warnings.map((line) => `- ${line}`));
  }
  if (smoke.suggestions.length > 0) {
    lines.push("", tr("建议："));
    lines.push(...smoke.suggestions.map((line) => `- ${line}`));
  }
  if (smoke.configWarning !== null) {
    lines.push("", tr("配置目录警告：{0}", smoke.configWarning));
  }
  if (smoke.settingsWarning !== null) {
    lines.push("", tr("设置读取警告：{0}", smoke.settingsWarning));
  }
  return lines.join("\n");
}

/** 启动计划徽标（来源 + 随包兜底信息）。 */
function planBadgeClass(source: string): string {
  switch (source) {
    case "custom":
      return "badge warn";
    case "bundled":
      return "badge ok";
    default:
      return "badge error";
  }
}

function planSourceLabel(source: string): string {
  switch (source) {
    case "custom":
      return tr("自定义 mpv");
    case "bundled":
      return tr("随包 mpv");
    case "unavailable":
      return tr("未找到 mpv");
    default:
      return source;
  }
}

function EffectivePlan({ plan }: { plan: MpvEffectivePlanDto }) {
  return (
    <div className="mpv-adv-effective" aria-label={tr("当前生效的 mpv 启动计划")}>
      <div className="mpv-adv-row">
        <span className={planBadgeClass(plan.source)}>{planSourceLabel(plan.source)}</span>
        {plan.version !== null && <span className="card-meta">v{plan.version}</span>}
        {plan.configDir !== null && (
          <span className="badge neutral">{tr("配置目录已生效")}</span>
        )}
      </div>
      <div className="mpv-adv-row">
        <span className="muted">mpv.exe：</span>
        <span className="mono">{plan.exePath ?? "—"}</span>
        {plan.exePath !== null && (
          <MakemkvCopyButton text={plan.exePath} label={tr("生效的 mpv 路径")} />
        )}
      </div>
      <div className="mpv-adv-row">
        <span className="muted">{tr("配置目录：")}</span>
        <span className="mono">{plan.configDir ?? tr("—（未设置）")}</span>
        {plan.configDir !== null && (
          <MakemkvCopyButton text={plan.configDir} label={tr("生效的配置目录")} />
        )}
      </div>
      <div className="mpv-adv-row">
        <span className="muted">{tr("随包备用：")}</span>
        <span className="mono">{plan.bundledExePath ?? tr("—（未安装）")}</span>
        {plan.bundledVersion !== null && <span className="card-meta">v{plan.bundledVersion}</span>}
      </div>
      {plan.configWarning !== null && (
        <div className="hint-line" role="status">
          {plan.configWarning}
        </div>
      )}
      <div className="muted">{plan.note}</div>
    </div>
  );
}

function SmokeCheckList({ smoke }: { smoke: MpvCustomSmokeResultDto }) {
  return (
    <div className="mpv-adv-smoke" aria-label={tr("兼容性检查结果")}>
      <div className="mpv-adv-row">
        <span className={`badge ${smoke.passed ? "ok" : "error"}`}>
          {smoke.passed ? tr("检查通过") : tr("检查未通过")}
        </span>
        {smoke.version !== null && <span className="card-meta">v{smoke.version}</span>}
        <span className="card-meta">{smoke.summary}</span>
        <MakemkvCopyButton text={smokeReportText(smoke)} label={tr("检查报告全文")} />
      </div>
      <ul className="mpv-adv-checks">
        {smoke.report.checks.map((check) => (
          <li
            key={check.id}
            className={check.ok ? "mpv-adv-check" : "mpv-adv-check is-bad"}
          >
            <div className="mpv-adv-check-title">
              <span className={check.ok ? "badge ok" : check.severity === "hard" ? "badge error" : "badge warn"}>
                {check.ok ? tr("通过") : check.severity === "hard" ? tr("严重失败") : tr("警告")}
              </span>
              <strong>{check.title}</strong>
              <span className="card-meta mono">{check.id}</span>
            </div>
            <div className="mpv-adv-check-detail">{check.detail}</div>
          </li>
        ))}
      </ul>
      {!smoke.passed && smoke.report.hardFailures.length > 0 && (
        <div className="mkv-terminal-note">
          {tr("检查失败，启用后将回退到内置 mpv · {0}", smoke.report.hardFailures.join("；"))}
        </div>
      )}
      {smoke.configWarning !== null && (
        <div className="hint-line" role="status">
          {smoke.configWarning}
        </div>
      )}
      {smoke.settingsWarning !== null && (
        <div className="hint-line" role="status">
          {smoke.settingsWarning}
        </div>
      )}
      {!smoke.passed && smoke.suggestions.length > 0 && (
        <details className="mkv-advanced">
          <summary>{tr("排查建议")}</summary>
          <ul className="mkv-switch-list">
            {smoke.suggestions.map((line) => (
              <li key={line}>{line}</li>
            ))}
          </ul>
        </details>
      )}
    </div>
  );
}

/**
 * R82：mpv 高级设置卡片（设置页/播放页）。
 *
 * 语义（用户已确认的方案）：
 * - **随包 mpv 保持默认与兜底**：`useCustomMpv=false` 时完全走依赖探测路径；
 * - 启用自定义 mpv 后，**每次 `player_start` 启动前自动冒烟**（路径/PE x64/`--version`/
 *   full 构建/jar 版本），失败自动回退随包 mpv 并把原因写进 `player_status`；
 * - 自定义配置目录独立生效：目录存在时启动加 `--config=yes --config-dir=<dir>`（本应用
 *   关键命令行参数优先于配置文件）；目录不存在只告警并回退默认；
 * - 「测试冒烟」可保存前先验证表单值（唯一执行 `mpv --no-config --version`，不启动播放器/
 *   不加载媒体/不访问光驱）；失败报告可复制。
 *
 * 本卡片不自动运行 mpv（进入页面只读设置文件 + 依赖元数据）。
 */
export function MpvAdvancedSettings() {
  const toast = useToast();
  const mountedRef = useRef(true);
  const [form, setForm] = useState<SettingsForm>(EMPTY_FORM);
  const [result, setResult] = useState<MpvCustomSettingsResultDto | null>(null);
  const [loadedAt, setLoadedAt] = useState<Date | null>(null);
  const [smoke, setSmoke] = useState<MpvCustomSmokeResultDto | null>(null);
  const [importResult, setImportResult] = useState<MpvConfigImportResultDto | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<
    "load" | "save" | "smoke" | "reset" | "import" | null
  >(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const load = useCallback(async () => {
    setBusy("load");
    setError(null);
    try {
      const next = await mpvCustomSettingsGet();
      if (!mountedRef.current) return;
      setForm(formFromSettings(next.settings));
      setResult(next);
      setLoadedAt(new Date());
      setSmoke(null);
    } catch (loadError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(loadError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const save = useCallback(async () => {
    const built = buildSettings(form);
    if (!built.ok) {
      setError(`[MPV_CUSTOM_INVALID] ${built.message}`);
      return;
    }
    setBusy("save");
    setError(null);
    try {
      const next = await mpvCustomSettingsSet(built.settings);
      if (!mountedRef.current) return;
      setForm(formFromSettings(next.settings));
      setResult(next);
      setLoadedAt(new Date());
      setSmoke(null);
      toast.push({
        source: "user",
        kind: "success",
        title: tr("mpv 高级设置已保存"),
        message:
          next.settings.useCustomMpv && next.settings.mpvPath !== ""
            ? tr("下次播放前会自动检查兼容性，失败时回退到随包 mpv。")
            : tr("已恢复为随包 mpv。"),
        detail: next.settingsPath === "" ? undefined : tr("文件：{0}", next.settingsPath),
      });
    } catch (saveError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(saveError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [form, toast]);

  const runSmoke = useCallback(async () => {
    const built = buildSettings(form);
    if (!built.ok) {
      setError(`[MPV_CUSTOM_INVALID] ${built.message}`);
      return;
    }
    setBusy("smoke");
    setError(null);
    try {
      const next = await mpvCustomSmokeTest(built.settings);
      if (!mountedRef.current) return;
      setSmoke(next);
      toast.push({
        source: "user",
        kind: next.passed ? "success" : "warn",
        title: next.passed ? tr("自定义 mpv 兼容性检查通过") : tr("自定义 mpv 兼容性检查未通过"),
        message: next.passed
          ? tr("该 mpv 会在下次播放时启用。")
          : tr("启用后会自动回退到随包 mpv，请按报告修正后重试。"),
        detail: smokeReportText(next),
      });
    } catch (smokeError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(smokeError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [form, toast]);

  const reset = useCallback(async () => {
    setBusy("reset");
    setError(null);
    try {
      const next = await mpvCustomSettingsSet(DEFAULT_SETTINGS);
      if (!mountedRef.current) return;
      setForm(formFromSettings(next.settings));
      setResult(next);
      setLoadedAt(new Date());
      setSmoke(null);
      toast.push({
        source: "user",
        kind: "info",
        title: tr("已恢复默认"),
        message: tr("已关闭自定义 mpv 并使用随包 mpv；自定义配置目录/附加参数均已清空。"),
      });
    } catch (resetError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(resetError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [toast]);

  const update = (patch: Partial<SettingsForm>) =>
    setForm((current) => ({ ...current, ...patch }));

  /**
   * mpv.exe「浏览…」：系统文件选择器（`dialog_pick_file`，*.exe）。
   *
   * - 用户取消返回 `null`：不提示、不改值；
   * - 只写回表单，**不保存、不运行 mpv**（客户端/后端校验与冒烟流程不变）；
   * - 选择器不可用/路径过长：可复制 toast，仍可手输。
   */
  const browseMpvPath = async () => {
    const current = form.mpvPath.trim();
    try {
      const picked = await dialogPickFile({
        title: tr("选择 mpv.exe"),
        defaultPath: isAbsoluteWindowsPath(current) ? current : null,
        filters: [
          { name: tr("mpv 可执行文件 (*.exe)"), extensions: ["exe"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked === null) return;
      if (!mountedRef.current) return;
      update({ mpvPath: picked });
      if (error !== null) setError(null);
    } catch (pickError) {
      toast.pushError(
        tr("打开文件选择器失败"),
        pickError,
        tr("系统选择器不可用；可手动输入路径。"),
        "user",
      );
    }
  };

  /**
   * 配置目录「浏览…」：系统目录选择器（`dialog_pick_folder`）。
   *
   * 取消 = `null` 不提示；只写回表单（不保存/不运行 mpv）；目录不存在仍由后端告警回退默认。
   */
  const browseConfigDir = async () => {
    const current = form.mpvConfigDir.trim();
    try {
      const picked = await dialogPickFolder({
        title: tr("选择 mpv 配置目录"),
        defaultPath: isAbsoluteWindowsPath(current) ? current : null,
      });
      if (picked === null) return;
      if (!mountedRef.current) return;
      update({ mpvConfigDir: picked });
      if (error !== null) setError(null);
    } catch (pickError) {
      toast.pushError(
        tr("打开目录选择器失败"),
        pickError,
        tr("系统选择器不可用；可手动输入路径。"),
        "user",
      );
    }
  };

  /**
   * 「导入 mpv.conf…」：把用户选择的配置文件复制到应用管理目录
   * （`%LOCALAPPDATA%\Blushift\mpv-config\mpv.conf`；覆盖前后端自动备份为 `.bak-<时间>`），
   * 成功后把 `mpvConfigDir` 填为应用管理目录并**保存设置**（其它表单字段原样保留）。
   *
   * 只复制单个文件：`scripts/`、字体、相对 `include` 的依赖都不会一起复制；需要完整脚本
   * 目录时仍应使用「浏览…」直接选择原配置目录。导入/保存都不运行 mpv、不解析脚本。
   */
  const importMpvConfig = async () => {
    try {
      const picked = await dialogPickFile({
        title: tr("选择要导入的 mpv.conf"),
        filters: [
          { name: tr("mpv 配置文件 (*.conf, *.txt)"), extensions: ["conf", "txt"] },
          { name: tr("所有文件"), extensions: [] },
        ],
      });
      if (picked === null || !mountedRef.current) return;
      setBusy("import");
      setError(null);
      const imported = await mpvCustomImportConfig(picked);
      if (!mountedRef.current) return;
      // 先把应用管理目录写回表单（即使保存失败，用户也能看到并手动重试保存）。
      const nextForm: SettingsForm = { ...form, mpvConfigDir: imported.configDir };
      update({ mpvConfigDir: imported.configDir });
      setImportResult(imported);

      const built = buildSettings(nextForm);
      if (!built.ok) {
        setError(
          tr("[MPV_CUSTOM_INVALID] {0}（mpv.conf 已导入 {1}，但设置未保存）", built.message, imported.importedPath),
        );
        return;
      }
      const saved = await mpvCustomSettingsSet(built.settings);
      if (!mountedRef.current) return;
      setForm(formFromSettings(saved.settings));
      setResult(saved);
      setLoadedAt(new Date());
      setSmoke(null);
      toast.push({
        source: "user",
        kind: "success",
        title: tr("已导入 mpv.conf 并保存配置目录"),
        message:
          tr("只复制了 mpv.conf；scripts、字体与 include 依赖不会一起复制。") +
          (imported.backupPath !== null ? tr("原有配置已备份。") : ""),
        detail: [
          tr("应用管理目录：{0}", imported.configDir),
          tr("导入文件：{0}", imported.importedPath),
          imported.backupPath !== null ? tr("原文件备份：{0}", imported.backupPath) : "",
        ]
          .filter((line) => line !== "")
          .join("\n"),
      });
    } catch (importError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(importError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  };

  const busyAny = busy !== null;
  const useCustom = form.useCustomMpv;

  return (
    <section className="card" aria-label={tr("mpv 高级设置")}>
      <div className="card-head">
        <h2 className="card-title">{tr("mpv 高级设置")}</h2>
        <div className="card-head-actions">
          {loadedAt !== null && (
            <span className="card-meta">{tr("读取于 {0}", formatTime(loadedAt))}</span>
          )}
          <button
            type="button"
            className="btn small ghost"
            onClick={() => void load()}
            disabled={busyAny}
            title={tr("重新读取设置")}
          >
            {busy === "load" ? tr("读取中…") : tr("重新读取")}
          </button>
          <button
            type="button"
            className="btn small primary"
            onClick={() => void save()}
            disabled={busyAny}
            title={tr("保存到 %LOCALAPPDATA%\\Blushift\\mpv-settings.json")}
          >
            {busy === "save" ? tr("保存中…") : tr("保存设置")}
          </button>
        </div>
      </div>

      <p className="mkv-card-desc">
        {tr("默认使用随包 mpv。启用自定义 mpv 后，每次播放前会自动检查兼容性，失败时回退到随包 mpv；配置目录与附加参数仅作用于播放。")}
      </p>

      {result !== null && result.warning !== null && (
        <div className="hint-line" role="status">
          {tr("设置读取警告 · {0}", result.warning)}
        </div>
      )}

      {error !== null && (
        <ErrorNote
          title={tr("mpv 高级设置操作失败")}
          message={error}
          hint={tr("路径必须是 mpv.exe 绝对路径；危险附加参数会被拒绝。")}
          onDismiss={() => setError(null)}
        />
      )}

      <div className="mkv-form-grid">
        <label className="cd-field mkv-check-row" htmlFor="mpv-use-custom">
          <span className="cd-field-label">{tr("自定义 mpv")}</span>
          <span className="mkv-inline-row">
            <input
              id="mpv-use-custom"
              type="checkbox"
              checked={useCustom}
              disabled={busyAny}
              onChange={(event) => update({ useCustomMpv: event.target.checked })}
            />
          </span>
        </label>

        <div className="cd-field mkv-field-wide">
          <label className="cd-field-label" htmlFor="mpv-path">
            {tr("mpv.exe 路径（留空使用随包 mpv）")}
          </label>
          <div className="mkv-inline-row">
            <input
              id="mpv-path"
              type="text"
              className="cd-input"
              style={{ flex: "1 1 280px" }}
              spellCheck={false}
              autoComplete="off"
              placeholder={tr("例如 C:\\Tools\\mpv-full\\mpv.exe")}
              value={form.mpvPath}
              disabled={busyAny}
              onChange={(event) => update({ mpvPath: event.target.value })}
            />
            <button
              type="button"
              className="btn small ghost"
              disabled={busyAny}
              onClick={() => void browseMpvPath()}
              title={tr("选择 mpv.exe")}
            >
              {tr("浏览…")}
            </button>
          </div>
        </div>

        <div className="cd-field mkv-field-wide">
          <label className="cd-field-label" htmlFor="mpv-config-dir">
            {tr("自定义配置目录（留空则不使用）")}
          </label>
          <div className="mkv-inline-row">
            <input
              id="mpv-config-dir"
              type="text"
              className="cd-input"
              style={{ flex: "1 1 280px" }}
              spellCheck={false}
              autoComplete="off"
              placeholder={tr("例如 C:\\Tools\\mpv-full\\config")}
              value={form.mpvConfigDir}
              disabled={busyAny}
              onChange={(event) => update({ mpvConfigDir: event.target.value })}
            />
            <button
              type="button"
              className="btn small ghost"
              disabled={busyAny}
              onClick={() => void browseConfigDir()}
              title={tr("选择配置目录")}
            >
              {tr("浏览…")}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={busyAny}
              onClick={() => void importMpvConfig()}
              title={tr("把 mpv.conf 导入应用配置目录")}
            >
              {busy === "import" ? tr("导入中…") : tr("导入 mpv.conf…")}
            </button>
          </div>
          <p className="mkv-card-note">
            {tr("只复制单个 mpv.conf；scripts、字体与相对 include 不会一起复制。需要完整目录时请用「浏览…」。")}
          </p>
          {importResult !== null && (
            <div className="mkv-settings-path">
              <span className="muted">{tr("已导入：")}</span>
              <span className="mono">{importResult.importedPath}</span>
              <MakemkvCopyButton
                text={importResult.importedPath}
                label={tr("导入的 mpv.conf 路径")}
              />
              {importResult.backupPath !== null && (
                <>
                  <span className="muted">{tr("原文件备份：")}</span>
                  <span className="mono">{importResult.backupPath}</span>
                  <MakemkvCopyButton
                    text={importResult.backupPath}
                    label={tr("mpv.conf 备份路径")}
                  />
                </>
              )}
            </div>
          )}
        </div>

        <label className="cd-field mkv-field-wide" htmlFor="mpv-extra-args">
          <span className="cd-field-label">
            {tr("附加参数（每行一个")} <code>{tr("--选项[=值]")}</code>{tr("，仅自定义 mpv）")}
          </span>
          <textarea
            id="mpv-extra-args"
            className="cd-input mkv-textarea"
            spellCheck={false}
            placeholder={tr("例如（每行一个）：\n--vo=gpu-next\n--hwdec=auto-safe")}
            value={form.extraArgsText}
            disabled={busyAny}
            onChange={(event) => update({ extraArgsText: event.target.value })}
          />
        </label>
      </div>

      <div className="mkv-inline-row">
        <button
          type="button"
          className="btn"
          onClick={() => void runSmoke()}
          disabled={busyAny || form.mpvPath.trim() === ""}
          title={tr("执行 mpv --version 兼容性检查")}
        >
          {busy === "smoke" ? tr("检查中…") : tr("兼容性测试")}
        </button>
        <button
          type="button"
          className="btn ghost"
          onClick={() => void reset()}
          disabled={busyAny}
          title={tr("关闭自定义 mpv 并清空相关设置")}
        >
          {busy === "reset" ? tr("恢复中…") : tr("恢复默认")}
        </button>
      </div>

      {result !== null && <EffectivePlan plan={result.effective} />}

      {smoke !== null && <SmokeCheckList smoke={smoke} />}

      {result !== null && result.settingsPath !== "" && (
        <div className="mkv-settings-path">
          <span className="muted">{tr("配置文件：")}</span>
          <span className="mono">{result.settingsPath}</span>
          <MakemkvCopyButton text={result.settingsPath} label={tr("设置文件路径")} />
        </div>
      )}

      <p className="mkv-card-note">
        {tr("危险附加参数会被拒绝；配置目录可能加载本地脚本，请只指向可信目录。")}
      </p>
    </section>
  );
}
