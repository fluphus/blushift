import { tr } from "../i18n/text.ts";
import { useEffect, useRef, useState } from "react";
import { MediaIcon } from "./MediaStart";
import { DisclosureBody } from "./DisclosureBody";
import { useDriveReport, type DriveHardware } from "../hooks/useDriveHardware";
import { driveIdentity, libreStatus } from "../lib/driveHardware";
import { formatDriveBadge } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { driveStandardInfo, toErrorMessage } from "../lib/ipc";
import { describeMakemkvCliError } from "../lib/makemkv-cli";
import type { DiscInfoDto, DriveStandardInfoDto, DriveSummary } from "../lib/types";
import { DriveAutomation } from "./DriveAutomation";
import { DriveHardwareBar } from "./DriveHardwareBar";
import { DriveSelfTestResult, DriveSelfTestSummary, PioneerSettings } from "./DriveWorkspacePanel";
import { useGlobalTaskMonitor } from "./GlobalTaskMonitor";
import "./DriveOverview.css";

interface Props {
  drive: DriveSummary;
  disc: DiscInfoDto | null;
  hardware: DriveHardware;
  busy: boolean;
  refreshing: boolean;
  onRefresh: () => void;
}

export function DriveOverview({ drive, disc, hardware, busy, refreshing, onRefresh }: Props) {
  const { features, isWebUi, can } = useHostCapabilities();
  const { beginLocalProbe } = useGlobalTaskMonitor();
  const [probing, setProbing] = useState(false);
  const [standard, setStandard] = useState<DriveStandardInfoDto | null>(null);
  const [error, setError] = useState<string | null>(null);
  const { report, available, blocked, reading } = useDriveReport(hardware, drive, true, busy || refreshing || probing);
  // 打开调校面板时暂时让出详情位置，关闭后恢复用户自己的展开选择。
  const [detailsOpen, setDetailsOpen] = useState(true);
  const [pioneerOpen, setPioneerOpen] = useState(false);
  const test = report?.test;
  const testResult = test && !test.running ? test.result : undefined;
  const testHint = tr("将独占光驱，最长约 2 分钟。可能需要管理员权限。");
  const [testOpen, setTestOpen] = useState(!!test);
  const testTarget = useRef<HTMLElement>(null);
  const revealTest = useRef(false);
  const canTest = !isWebUi && features.driveControl && can("drive_self_test");
  const canRead = !isWebUi && can("drive_standard_info");
  // 按钮常处于窗口底边。仅在本次显式展开后露出说明，不因换驱或后台完成而抢滚动。
  useEffect(() => {
    if (!testOpen || !detailsOpen || pioneerOpen || !revealTest.current) return;
    const panel = testTarget.current;
    if (!panel) return;
    let cancelled = false;
    const transitions = panel.closest(".disclosure-body")?.getAnimations() ?? [];
    void Promise.allSettled(transitions.map((item) => item.finished)).then(() => {
      if (cancelled) return;
      revealTest.current = false;
      panel.scrollIntoView({ block: "nearest" });
    });
    return () => { cancelled = true; };
  }, [testOpen, detailsOpen, pioneerOpen]);

  const libre = report?.libre ?? null;
  const info = libre?.info;
  const badge = formatDriveBadge(drive.drive);
  const device = driveIdentity(drive, libre, null, standard);
  const pioneer = !refreshing && report && device.pioneer && features.driveControl && !isWebUi;
  const capabilities = [
    info?.dvdAllRegions && tr("DVD 全区"),
    info?.bdRawDataRead && tr("BD 原始数据"),
    info?.bdRawMetadataRead && tr("BD 原始元数据"),
    info?.unrestrictedReadSpeed && tr("不限速读取"),
  ].filter(Boolean);
  const identification = !reading && !report?.error && available && libre ? libreStatus(info?.status) : null;
  const status = reading ? tr("读取中…") : report?.error ? tr("未知") : !available ? tr("此端不可用") :
    identification ? identification.label ?? tr("未知") : blocked ? tr("等待空闲") : tr("等待读取");
  const tuning = !!pioneer && pioneerOpen;
  const expanded = !tuning && detailsOpen;

  // 只有这里的显式按钮允许启动只读提权助手。来源视图按设备和介质代次重新挂载。
  async function readStandard() {
    if (blocked || reading) return;
    setProbing(true);
    setError(null);
    const end = beginLocalProbe();
    try {
      const result = await driveStandardInfo(drive.drive);
      if (result.drive !== drive.drive) throw new Error(tr("光驱已切换，请重新读取。"));
      setStandard(result);
      setError(result.scsiError?.message ?? null);
    } catch (err) {
      setStandard(null);
      setError(toErrorMessage(err));
    } finally {
      setProbing(false);
      end();
    }
  }

  return (
    <section className="drive-overview" aria-label={badge + tr(" 光驱信息")}>
      <div className="drive-overview-row">
        <div className="drive-overview-name">
          <div>
            <strong>{device.model || badge}</strong>
            <span>{tr("固件 {0}", device.firmware || tr("未知"))}</span>
          </div>
          <span className="drive-libre" data-enabled={identification?.state === "enabled" || undefined}>LibreDrive {status}</span>
        </div>
        <div className="drive-overview-actions">
          {pioneer && (
            <button type="button" className="btn small ghost pioneer-trigger" aria-expanded={tuning} aria-controls="drive-pioneer"
              title={tr("静音、性能和 PureRead")} onClick={() => setPioneerOpen(!tuning)}>
              <svg width="15" height="15" viewBox="0 0 20 20" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round"
                fill="none" aria-hidden="true">
                <path d="M2 6h3m5 0h8M2 14h8m5 0h3" /><circle cx="7.5" cy="6" r="2.3"/><circle cx="12.5" cy="14" r="2.3"/>
              </svg>
              {tr("Pioneer 设置")}
            </button>
          )}
          <button type="button" className="btn small ghost" aria-expanded={expanded}
            aria-controls="drive-hardware" title={expanded ? tr("收起硬件详情") : tr("展开硬件详情")} onClick={() => {
              setPioneerOpen(false);
              setDetailsOpen(!expanded);
            }}>
            {tr("硬件详情")}
            <svg className="drive-chevron" width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.5"
              aria-hidden="true"><path d="m4 2 4 4-4 4" /></svg>
          </button>
          <button type="button" className="btn small ghost drive-refresh" disabled={blocked || reading}
            aria-busy={refreshing || reading} title={tr("刷新 {0} 的设备信息", badge)} aria-label={tr("刷新当前光驱信息")} onClick={onRefresh}>
            <MediaIcon kind="refresh" small />
          </button>
        </div>
      </div>
      {!expanded && !tuning && capabilities.length > 0 && (
        <div className="drive-overview-summary">{capabilities.join(" · ")}</div>
      )}
      <DriveAutomation key={drive.policyKey ?? drive.drive} drive={drive}
        blocked={busy || probing || reading || !!test?.running} refreshing={refreshing} />
      <DisclosureBody id="drive-hardware" open={expanded}>
        {report?.error && <p className="bs-diag-note" role="status">
          {describeMakemkvCliError(report.error) || report.error}
        </p>}
        <DriveHardwareBar drive={drive.drive} summary={drive} showDiagnostics disc={disc}
          scsi={null} standard={standard} libre={libre} />
        {(canRead || canTest) && (
          <div className="drive-spec-actions">
            {canRead && (
              <>
                <span className="bs-policy-text">{!standard && tr("— 表示未读取 · ")}{tr("查询可能需要管理员权限")}</span>
                <button type="button" className="btn small" disabled={blocked || reading} onClick={() => void readStandard()}>
                  {probing ? tr("读取中…") : standard ? tr("重新读取完整规格") : tr("读取完整规格")}
                </button>
              </>
            )}
            {canTest && (
              <button type="button" className="btn small ghost" aria-controls="drive-self-test" aria-expanded={testOpen}
                onClick={() => { revealTest.current = !testOpen; setTestOpen(!testOpen); }}>
                {test?.running ? tr("自检中…") : tr("硬件自检")} <MediaIcon kind="more" small />
              </button>
            )}
          </div>
        )}
        {canTest && (
          <DisclosureBody id="drive-self-test" open={testOpen}>
            <section ref={testTarget} className="drive-test" aria-label={badge + tr(" 硬件自检")}>
              <div className="drive-test-line">
                <strong>{tr("{0} SCSI 自检", badge)}</strong>
                <span className="drive-test-status" role="status" aria-atomic="true">
                  {test?.running ? tr("正在检查设备，请勿弹出光盘。") : test?.error ? <strong data-tone="warn">{test.error}</strong>
                    : testResult ? <DriveSelfTestSummary result={testResult} /> : testHint}
                </span>
                <button type="button" className="btn small" disabled={!report || blocked || hardware.reading !== null}
                  title={testHint} onClick={() => void hardware.runSelfTest(drive.drive)}>
                  {test?.running ? tr("自检中…") : test ? tr("重新自检") : tr("执行自检")}
                </button>
              </div>
              {testResult && <DriveSelfTestResult result={testResult} />}
            </section>
          </DisclosureBody>
        )}
        {error && <p className="bs-diag-note" role="status">{error}</p>}
      </DisclosureBody>
      {pioneer && (
        <DisclosureBody id="drive-pioneer" open={tuning}>
          <PioneerSettings key={report.generation} selected={drive.drive} blocked={!tuning || blocked || reading} />
        </DisclosureBody>
      )}
    </section>
  );
}
