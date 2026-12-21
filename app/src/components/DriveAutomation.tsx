import { useId, useLayoutEffect, useRef, useState } from "react";
import { labels, tr } from "../i18n/text.ts";
import { drivePolicy, triggerBlocked, withDrivePolicy, type DrivePolicyChoice } from "../lib/driveAutomation";
import { formatDriveBadge, normalizeDriveId } from "../lib/format";
import { toErrorMessage } from "../lib/ipc";
import type { DriveSummary, HeadlessSettings, HeadlessStatusDto } from "../lib/types";
import { HeadlessReviews } from "./HeadlessReviews";
import { useToast } from "./Toast";
import { automation, useDriveAutomation } from "./useDriveAutomation";

const POLICIES = labels({
  inherit: "跟随全局",
  observe: "仅识别",
  backup: "自动整盘备份",
  smart: "智能保存 MKV",
  review: "每次选片",
} satisfies Record<DrivePolicyChoice, string>);

function policyHint(settings: HeadlessSettings, policy: DrivePolicyChoice) {
  if (!settings.enabled) return tr("总开关已关闭，可在「自动备份」中启用。");
  if (policy === "observe") return tr("识别光盘后等待手动操作。");
  if (!settings.videoEnabled || !settings.allowedDiscKinds.length) {
    return tr("请在「自动备份」中启用影碟并选择光盘类型。");
  }
  if (policy === "review") return tr("每次读取影碟后，等你选片再保存 MKV。");
  if (policy === "smart") return tr("自动选择正片或分集，无法确定时等你选片。");
  if (policy === "backup") return tr("仅自动备份全局设置中勾选的影碟类型。");
  const scope = settings.mkvScope === "smart" ? POLICIES.smart
    : settings.mkvScope === "main" ? tr("仅主正片") : tr("全部标题");
  return tr("全局影碟设置 · {0}", settings.mode === "backup" ? tr("整盘备份") : scope);
}

function pendingHint(status: HeadlessStatusDto, drive: string) {
  const matches = (item: { drive: string }) => normalizeDriveId(item.drive) === normalizeDriveId(drive);
  if (status.reviews?.some(matches)) return tr("请先确认或忽略本次选片，再更改此光驱的设置。");
  if (status.pendingDrives?.some(matches) || status.queuedDrives?.some(matches)) {
    return tr("此光驱有等待中的任务，请等任务开始或先取消。");
  }
  return null;
}

interface Props {
  drive: DriveSummary;
  blocked: boolean;
  refreshing: boolean;
}

export function DriveAutomation({ drive, blocked, refreshing }: Props) {
  const state = useDriveAutomation("drive");
  const toast = useToast();
  const hintId = useId();
  const mounted = useRef(false);
  const [saving, setSaving] = useState<DrivePolicyChoice | null>(null);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const { status, action, readError } = state;
  useLayoutEffect(() => {
    if (status && !refreshing) automation.observeDrive(drive);
  }, [drive, refreshing, status]);
  if (!state.allowed) return null;
  const badge = formatDriveBadge(drive.drive);
  const current = status ? drivePolicy(status.settings, drive) : "inherit";
  const pending = status && pendingHint(status, drive.drive);
  const editable = state.canEdit && status && !pending && !action && !readError && !refreshing;

  async function change(choice: DrivePolicyChoice) {
    if (!editable || current === choice || automation.getSnapshot().action) return;
    setSaving(choice);
    try {
      const saved = await automation.save("policy", (now) => {
        if (!mounted.current) throw new Error(tr("光驱已切换，请重新读取。"));
        const wait = pendingHint(now, drive.drive);
        if (wait) throw new Error(wait);
        return withDrivePolicy(now.settings, drive, current, choice);
      });
      if (drivePolicy(saved.settings, drive) !== choice) throw new Error(tr("此端未保存光驱设置。"));
      toast.push({
        source: "user", kind: saved.warning ? "warn" : "success",
        message: tr("{0} 已设为「{1}」。", badge, POLICIES[choice]),
        detail: saved.warning ?? (triggerBlocked(saved) ? tr("仅保存偏好，插盘后仍需手动操作。") : undefined),
      });
    } catch (error) {
      toast.pushError(tr("{0} 的自动备份设置未保存", badge), error, undefined, "user");
    } finally {
      if (mounted.current) setSaving(null);
    }
  }

  return (
    <>
      <div className="drive-automation">
        <label>
          {tr("插盘后")}
          <select className="cd-input" aria-label={tr("{0} 插盘后的操作", badge)} aria-describedby={hintId}
            disabled={!editable} value={status ? saving ?? current : ""}
            onChange={(event) => void change(event.target.value as DrivePolicyChoice)}>
            {!status && <option value="">{tr("未读取设置")}</option>}
            {(Object.keys(POLICIES) as DrivePolicyChoice[]).map((choice) => (
              <option key={choice} value={choice}>{POLICIES[choice]}</option>
            ))}
          </select>
        </label>
        <span role="status" id={hintId} data-error={!!readError || undefined}>
          {readError ? toErrorMessage(readError) : saving ? tr("保存中…") : !status ? tr("读取中…")
            : triggerBlocked(status) ? tr("仅保存偏好，插盘后仍需手动操作。")
            : !state.canEdit ? tr("此端只能查看自动备份设置。")
            : pending ?? policyHint(status.settings, current)}
        </span>
        {(!!readError || !!status?.settings.enabled || !!pending) && (
          <button type="button" className="btn small ghost" disabled={!!action || state.reading}
            onClick={() => void automation.refresh()}>{tr("刷新状态")}</button>
        )}
      </div>
      {drive.mediaPresent !== false && (
        <HeadlessReviews state={state} drive={drive.drive} blocked={blocked} disabled={refreshing} />
      )}
    </>
  );
}
