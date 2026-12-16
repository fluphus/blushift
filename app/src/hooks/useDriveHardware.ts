import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { useGlobalTaskMonitor } from "../components/GlobalTaskMonitor";
import { deviceKey, selectedDevice } from "../lib/driveHardware";
import { formatDriveBadge, isValidDriveId, normalizeDriveId } from "../lib/format";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { cdListDrives, discLeaseSnapshot, discListDrives, driveSelfTest, makemkvDriveDetails, toErrorMessage } from "../lib/ipc";
import { getSelectedDrive } from "../lib/selectedDrive";
import type { DriveSelfTestDto, DriveSummary, MakemkvDriveDetailsDto } from "../lib/types";

interface DriveScan {
  /** 普通同步只更新列表，手动刷新可补识别空闲盘，批量诊断自行安排探测。 */
  reason: "sync" | "refresh" | "batch";
  target?: string;
  drives: DriveSummary[];
}

interface Report {
  device: string;
  generation: number;
  libre?: MakemkvDriveDetailsDto;
  test?: { running: true } | { running: false; result?: DriveSelfTestDto; error?: string };
  error?: string;
}

/** 窗口内共用一份硬件快照。换盘不影响设备能力，拔出、换驱或手动刷新会作废旧请求。 */
export function useDriveHardware() {
  const { beginLocalProbe } = useGlobalTaskMonitor();
  const [reports, setReports] = useState<Record<string, Report>>({});
  const latest = useRef(reports);
  const generation = useRef(0);
  const [reading, setReading] = useState<string | null>(null);
  const inFlight = useRef<string | null>(null);

  const reconcile = useCallback((list: DriveSummary[], refresh?: string) => {
    const next: Record<string, Report> = {};
    for (const item of list) {
      const key = deviceKey(item);
      const old = latest.current[item.drive];
      // 没有系统身份时，仅凭相同盘符不能确认上次 MakeMKV 识别到的仍是这台设备。
      const same = old?.device === key && !!item.identity?.vendor?.trim();
      next[item.drive] = same && (item.drive !== refresh || old.test?.running)
        ? old : { device: key, generation: ++generation.current, test: same ? old.test : undefined };
    }
    latest.current = next;
    setReports(next);
  }, []);

  // MakeMKV 的 f -l 和 --info 共用一个命令槽。快速切换时只补查当前可见的光驱。
  const read = useCallback(async (drive: string, automatic: boolean) => {
    const report = latest.current[drive];
    if (!report) return tr("设备已断开");
    if (report.test?.running) return tr("设备正在自检");
    if (inFlight.current) return tr("正在读取其他光驱");
    inFlight.current = drive;
    setReading(drive);
    const update = (result: Pick<Report, "libre" | "error">) => {
      if (latest.current[drive] !== report) return;
      latest.current = { ...latest.current, [drive]: { ...report, ...result } };
      setReports(latest.current);
    };
    try {
      const device = drive.startsWith("sr") ? formatDriveBadge(drive) : drive;
      const result = await makemkvDriveDetails(device, automatic ? 8000 : null);
      if (!selectedDevice(drive, result)) throw new Error(tr("未能核对光驱，请刷新设备信息。"));
      const error = result.timedOut ? tr("读取超时") : result.cancelled ? tr("已取消读取")
        : result.infoExitCode != null && result.infoExitCode !== 0 ? tr("MakeMKV 未能读取完整信息") : undefined;
      update({ libre: error ? { ...result, info: null } : result, error });
      return error;
    } catch (err) {
      const error = toErrorMessage(err);
      update({ libre: undefined, error });
      return error;
    } finally {
      inFlight.current = null;
      setReading(null);
    }
  }, []);

  // 只由当前设备上的显式操作启动。切换页面保留结果，同盘符换驱后忽略迟到的回复。
  const runSelfTest = useCallback(async (drive: string) => {
    const report = latest.current[drive];
    if (!report || report.test?.running || inFlight.current || getSelectedDrive() !== drive) return;
    const update = (test: Report["test"]) => {
      const current = latest.current[drive];
      if (current?.generation !== report.generation) return;
      latest.current = { ...latest.current, [drive]: { ...current, test } };
      setReports(latest.current);
    };
    update({ running: true });
    const end = beginLocalProbe();
    try {
      const leases = await discLeaseSnapshot();
      if (latest.current[drive]?.generation !== report.generation || getSelectedDrive() !== drive) {
        update(report.test);
        return;
      }
      if (leases.some((lease) => normalizeDriveId(lease.drive) === drive)) {
        throw new Error(tr("光驱正在使用，请等它空闲后再自检。"));
      }
      const result = await driveSelfTest(drive);
      if (normalizeDriveId(result.drive) !== drive) throw new Error(tr("无法核对自检的设备，请刷新光驱列表。"));
      update({ running: false, result });
    } catch (err) {
      update({ running: false, error: toErrorMessage(err) });
    } finally {
      end();
    }
  }, [beginLocalProbe]);

  // 来源、侧栏和硬件诊断共用枚举结果。旧的请求即使最后返回也不能恢复已拔出的设备。
  const [scan, setScan] = useState<DriveScan | null>(null);
  const [drivesBusy, setDrivesBusy] = useState(false);
  const [drivesError, setDrivesError] = useState<string | null>(null);
  const sequence = useRef(0);
  const listed = useRef(false);
  const loadDrives = useCallback(async (reason: DriveScan["reason"] = "sync", target?: string) => {
    if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) {
      setScan({ drives: [], reason });
      return null;
    }
    const id = ++sequence.current;
    setDrivesBusy(true);
    setDrivesError(null);
    try {
      let list: DriveSummary[];
      try {
        list = await discListDrives();
      } catch (error) {
        if (id !== sequence.current) return null;
        setDrivesError(toErrorMessage(error));
        if (reason === "batch") throw error;
        // 枚举失败不能当作拔出设备。仅首次缺少列表时尝试兼容旧宿主的 CD 接口。
        if (listed.current) return null;
        const fallback = await cdListDrives().catch(() => []);
        list = fallback.map(({ drive, label }) => ({ drive, label, ready: label !== null }));
      }
      if (id !== sequence.current) return null;
      const drives = list.filter((d) => isValidDriveId(d.drive)).sort((a, b) => a.drive.localeCompare(b.drive));
      listed.current = true;
      reconcile(drives, target);
      setScan({ drives, reason, target });
      return drives;
    } finally {
      if (id === sequence.current) setDrivesBusy(false);
    }
  }, [reconcile]);

  return { reports, reading, read, runSelfTest, scan, loadDrives, drivesBusy, drivesError, setDrivesError };
}

export type DriveHardware = ReturnType<typeof useDriveHardware>;

/** 仅在当前来源空闲时自动补齐设备信息。识盘、标准 SCSI、调校均不走这里。 */
export function useDriveReport(
  hardware: DriveHardware, item: DriveSummary | undefined, active: boolean, busy: boolean,
) {
  const { isWebUi, can } = useHostCapabilities();
  const { leasesLoaded, leases, activeRips, activeProbes } = useGlobalTaskMonitor();
  const drive = item?.drive;
  const cached = drive && hardware.reports[drive];
  const report = cached && item && cached.device === deviceKey(item) ? cached : undefined;
  const available = !isWebUi && can("makemkv_drive_details");
  const blocked = !leasesLoaded || busy || !!report?.test?.running ||
    leases.some((lease) => lease.drive === drive || lease.kind === "playback") ||
    activeRips.some((job) => job.drive === drive) || activeProbes.some((job) => job.drive === drive);
  const { read, reading } = hardware;

  useEffect(() => {
    if (!active || !available || blocked || !drive || !report || reading ||
      report.libre || report.error) return;
    // 让首帧和已有的识盘任务先运行。短暂停留或 StrictMode 重挂不会启动重复命令。
    let cancelled = false;
    const timer = window.setTimeout(async () => {
      // f -l 会列举所有设备。确认最新租约后再启动 CLI，等待期间切页或换驱则作废。
      const fresh = await discLeaseSnapshot().catch(() => null);
      if (cancelled || !fresh || getSelectedDrive() !== drive ||
        fresh.some((lease) => normalizeDriveId(lease.drive) === drive || lease.kind === "playback")) return;
      void read(drive, true);
    }, 150);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [active, available, blocked, drive, read, reading, report]);

  return { report, available, blocked, reading: reading === drive };
}
