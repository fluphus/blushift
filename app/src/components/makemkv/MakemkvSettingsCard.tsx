import { tr } from "../../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { formatTime } from "../../lib/format";
import { useHostCapabilities } from "../../lib/hostCapabilities";
import {
  debugFormValue,
  describeMakemkvCliError,
  parseOptionalInt,
  parseTriStateBool,
  summarizeMakemkvSettings,
  triStateBoolValue,
} from "../../lib/makemkv-cli";
import { makemkvCliSettingsGet, makemkvCliSettingsSet, toErrorMessage } from "../../lib/ipc";
import type { MakemkvCliSettings } from "../../lib/types";
import { ErrorNote } from "../ErrorNote";
import { useToast } from "../Toast";
import { MakemkvCopyButton } from "./MakemkvCopyButton";

interface SettingsForm {
  cacheMb: string;
  minlength: string;
  directio: string;
  noscan: string;
  debugMode: string;
  debugFile: string;
  upnp: string;
  bindIp: string;
  bindPort: string;
  decrypt: string;
}

const EMPTY_FORM: SettingsForm = {
  cacheMb: "",
  minlength: "",
  directio: "",
  noscan: "",
  debugMode: "",
  debugFile: "",
  upnp: "",
  bindIp: "",
  bindPort: "",
  decrypt: "",
};

function formFromSettings(settings: MakemkvCliSettings): SettingsForm {
  let debugMode = "";
  let debugFile = "";
  if (settings.debug !== null) {
    if (settings.debug === "") {
      debugMode = "on";
    } else {
      debugMode = "file";
      debugFile = settings.debug;
    }
  }
  return {
    cacheMb: settings.cacheMb === null ? "" : String(settings.cacheMb),
    minlength: settings.minlength === null ? "" : String(settings.minlength),
    directio: triStateBoolValue(settings.directio),
    noscan: triStateBoolValue(settings.noscan),
    debugMode,
    debugFile,
    upnp: triStateBoolValue(settings.upnp),
    bindIp: settings.bindIp ?? "",
    bindPort: settings.bindPort === null ? "" : String(settings.bindPort),
    decrypt: triStateBoolValue(settings.decrypt),
  };
}

type BuildResult =
  | { ok: true; settings: MakemkvCliSettings }
  | { ok: false; message: string };

/** 表单 → DTO（严格客户端校验；语义仍由后端 `[MAKEMKV_INVALID_SETTINGS]` 最终把关）。 */
function buildSettings(form: SettingsForm): BuildResult {
  const cache = parseOptionalInt(form.cacheMb, "cacheMb", 1, 4096);
  if (!cache.ok) return cache;
  const minlength = parseOptionalInt(form.minlength, "minlength", 0, 86400);
  if (!minlength.ok) return minlength;
  const bindPort = parseOptionalInt(form.bindPort, "bindPort", 1, 65535);
  if (!bindPort.ok) return bindPort;
  const bindIp = form.bindIp.trim();
  if (form.bindIp !== "" && bindIp === "") {
    return { ok: false, message: tr("bindIp 留空则不设置；请清空输入框或填写有效的 IP 地址。") };
  }
  const debug = debugFormValue(form.debugMode, form.debugFile);
  if (debug === undefined) {
    return { ok: false, message: tr("debug 选择「指定调试文件」时必须填写文件路径（或改为「仅启用 --debug」）。") };
  }
  return {
    ok: true,
    settings: {
      cacheMb: cache.value,
      minlength: minlength.value,
      directio: parseTriStateBool(form.directio),
      noscan: parseTriStateBool(form.noscan),
      debug,
      upnp: parseTriStateBool(form.upnp),
      bindIp: bindIp === "" ? null : bindIp,
      bindPort: bindPort.value,
      decrypt: parseTriStateBool(form.decrypt),
    },
  };
}

function BoolSelect(props: {
  id: string;
  label: string;
  value: string;
  disabled?: boolean;
  onChange: (value: string) => void;
}) {
  return (
    <label className="cd-field" htmlFor={props.id}>
      <span className="cd-field-label">{props.label}</span>
      <select
        id={props.id}
        className="cd-select"
        value={props.value}
        disabled={props.disabled ?? false}
        onChange={(event) => props.onChange(event.target.value)}
      >
        <option value="">{tr("默认（不传参）")}</option>
        <option value="true">true</option>
        <option value="false">false</option>
      </select>
    </label>
  );
}

/**
 * 全局开关默认值卡片（R79 `makemkv_cli_settings_get/set` → R81 UI）。
 *
 * 语义：`null` / 留空 = **不追加该开关**（用 MakeMKV 自身偏好）；保存是**整体替换**。
 * 这些默认值作用于抓取页探测（info）、抓取（mkv）与整盘备份（backup）；`-r` 始终开启。
 * 备份卡片还提供**请求级覆盖**（仅本次任务生效，优先于这里）。
 */
export function MakemkvSettingsCard() {
  const { can } = useHostCapabilities();
  const canSave = can("makemkv_cli_settings_set");
  const toast = useToast();
  const mountedRef = useRef(true);
  const [form, setForm] = useState<SettingsForm>(EMPTY_FORM);
  const [saved, setSaved] = useState<MakemkvCliSettings | null>(null);
  const [settingsPath, setSettingsPath] = useState<string>("");
  const [warning, setWarning] = useState<string | null>(null);
  const [loadedAt, setLoadedAt] = useState<Date | null>(null);
  const [busy, setBusy] = useState<"load" | "save" | null>(null);
  const [error, setError] = useState<string | null>(null);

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
      const result = await makemkvCliSettingsGet();
      if (!mountedRef.current) return;
      setForm(formFromSettings(result.settings));
      setSaved(result.settings);
      setSettingsPath(result.settingsPath);
      setWarning(result.warning);
      setLoadedAt(new Date());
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
      setError(`[MAKEMKV_INVALID_SETTINGS] ${built.message}`);
      return;
    }
    setBusy("save");
    setError(null);
    try {
      const result = await makemkvCliSettingsSet(built.settings);
      if (!mountedRef.current) return;
      setForm(formFromSettings(result.settings));
      setSaved(result.settings);
      setSettingsPath(result.settingsPath);
      setWarning(result.warning);
      setLoadedAt(new Date());
      toast.push({
        source: "user",
        kind: "success",
        title: tr("MakeMKV CLI 全局设置已保存"),
        message: tr("后续 info / mkv / backup 会应用新默认值。"),
        detail: result.settingsPath === "" ? undefined : tr("文件：{0}", result.settingsPath),
      });
    } catch (saveError) {
      if (!mountedRef.current) return;
      setError(toErrorMessage(saveError));
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [form, toast]);

  const update = (patch: Partial<SettingsForm>) => setForm((current) => ({ ...current, ...patch }));
  const busyAny = busy !== null;

  return (
    <section className="card" aria-label={tr("MakeMKV CLI 全局开关默认值")}>
      <div className="card-head">
        <h2 className="card-title">{tr("MakeMKV 全局开关")}</h2>
        <div className="card-head-actions">
          <button
            type="button"
            className="btn small ghost"
            onClick={() => void load()}
            disabled={busyAny}
            title={tr("重新读取设置")}
          >
            {busy === "load" ? tr("读取中…") : tr("重新读取")}
          </button>
          {canSave && (
            <button
              type="button"
              className="btn small primary"
              onClick={() => void save()}
              disabled={busyAny}
              title={tr("保存设置")}
            >
              {busy === "save" ? tr("保存中…") : tr("保存设置")}
            </button>
          )}
        </div>
      </div>

      <p className="mkv-card-desc">
        {tr("info / mkv / backup 的全局默认参数，留空则不传。单次任务设置优先于此配置，保存后会整体更新。")}
      </p>
      {!canSave && (
        <div className="capability-note">{tr("MakeMKV 全局开关修改仅桌面端可用；当前值仍可查看。")}</div>
      )}

      {warning !== null && (
        <div className="hint-line" role="status">
          {tr("无法读取设置，已使用默认值 · {0}", warning)}
        </div>
      )}

      {error !== null && (
        <ErrorNote
          title={tr("设置操作失败")}
          message={error}
          hint={describeMakemkvCliError(error)}
          onDismiss={() => setError(null)}
        />
      )}

      <div className="mkv-form-grid">
        <label className="cd-field" htmlFor="mkv-set-cache">
          <span className="cd-field-label">cacheMb（--cache，MB）</span>
          <input
            id="mkv-set-cache"
            type="number"
            min={1}
            max={4096}
            className="cd-input"
            placeholder={tr("留空则不传（默认 info 128 / mkv 1024 / backup 128）")}
            value={form.cacheMb}
            disabled={busyAny}
            onChange={(event) => update({ cacheMb: event.target.value })}
          />
        </label>
        <label className="cd-field" htmlFor="mkv-set-minlength">
          <span className="cd-field-label">{tr("minlength（--minlength，秒）")}</span>
          <input
            id="mkv-set-minlength"
            type="number"
            min={0}
            max={86400}
            className="cd-input"
            placeholder={tr("留空则不传（默认 0）")}
            value={form.minlength}
            disabled={busyAny}
            onChange={(event) => update({ minlength: event.target.value })}
          />
        </label>
        <BoolSelect
          id="mkv-set-directio"
          label="directio（--directio=true|false）"
          value={form.directio}
          disabled={busyAny}
          onChange={(value) => update({ directio: value })}
        />
        <BoolSelect
          id="mkv-set-noscan"
          label="noscan（--noscan）"
          value={form.noscan}
          disabled={busyAny}
          onChange={(value) => update({ noscan: value })}
        />
        <BoolSelect
          id="mkv-set-upnp"
          label="upnp（--upnp=true|false）"
          value={form.upnp}
          disabled={busyAny}
          onChange={(value) => update({ upnp: value })}
        />
        <BoolSelect
          id="mkv-set-decrypt"
          label={tr("backup 默认 decrypt（--decrypt）")}
          value={form.decrypt}
          disabled={busyAny}
          onChange={(value) => update({ decrypt: value })}
        />
        <label className="cd-field" htmlFor="mkv-set-bindip">
          <span className="cd-field-label">bindIp（--bindip）</span>
          <input
            id="mkv-set-bindip"
            type="text"
            className="cd-input"
            placeholder={tr("留空则不传（IPv4/IPv6 地址）")}
            spellCheck={false}
            autoComplete="off"
            value={form.bindIp}
            disabled={busyAny}
            onChange={(event) => update({ bindIp: event.target.value })}
          />
        </label>
        <label className="cd-field" htmlFor="mkv-set-bindport">
          <span className="cd-field-label">bindPort（--bindport）</span>
          <input
            id="mkv-set-bindport"
            type="number"
            min={1}
            max={65535}
            className="cd-input"
            placeholder={tr("留空则不传（1–65535）")}
            value={form.bindPort}
            disabled={busyAny}
            onChange={(event) => update({ bindPort: event.target.value })}
          />
        </label>
        <label className="cd-field" htmlFor="mkv-set-debugmode">
          <span className="cd-field-label">debug（--debug[=file]）</span>
          <select
            id="mkv-set-debugmode"
            className="cd-select"
            value={form.debugMode}
            disabled={busyAny}
            onChange={(event) => update({ debugMode: event.target.value })}
          >
            <option value="">{tr("默认（不传参）")}</option>
            <option value="on">{tr("仅启用 --debug")}</option>
            <option value="file">{tr("--debug=指定文件")}</option>
          </select>
        </label>
        <label className="cd-field" htmlFor="mkv-set-debugfile">
          <span className="cd-field-label">{tr("debug 文件路径")}</span>
          <input
            id="mkv-set-debugfile"
            type="text"
            className="cd-input"
            placeholder={form.debugMode === "file" ? tr("例如 D:\\mkv-debug.txt") : tr("仅在 debug = 指定文件时使用")}
            value={form.debugFile}
            disabled={busyAny || form.debugMode !== "file"}
            onChange={(event) => update({ debugFile: event.target.value })}
          />
        </label>
      </div>

      <div className="mkv-settings-summary">
        <div className="mkv-settings-summary-head">
          <span>{tr("当前已保存的默认值")}</span>
          {loadedAt !== null && <span className="muted">{tr("读取于 {0}", formatTime(loadedAt))}</span>}
        </div>
        {saved === null ? (
          <p className="muted">{tr("尚未读取（或读取失败）。")}</p>
        ) : (
          <ul className="mkv-switch-list">
            {summarizeMakemkvSettings(saved).map((item) => (
              <li key={item} className="mono">
                {item}
              </li>
            ))}
          </ul>
        )}
        {settingsPath !== "" && (
          <div className="mkv-settings-path">
            <span className="muted">{tr("配置文件：")}</span>
            <span className="mono">{settingsPath}</span>
            <MakemkvCopyButton text={settingsPath} label={tr("设置文件路径")} />
          </div>
        )}
      </div>
    </section>
  );
}
