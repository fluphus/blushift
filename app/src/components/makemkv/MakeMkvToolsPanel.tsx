import { tr } from "../../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { describeMakemkvCliError, makemkvDriveLetters } from "../../lib/makemkv-cli";
import { useHostCapabilities } from "../../lib/hostCapabilities";
import { makemkvCliDrives, toErrorMessage } from "../../lib/ipc";
import { makemkvDrivesCache } from "../../lib/pageProbeCache";
import type { MakemkvCliDrivesDto } from "../../lib/types";
import { ErrorNote } from "../ErrorNote";
import { useToast } from "../Toast";
import type { ToastSource } from "../Toast";
import { MakemkvDrivesCard } from "./MakemkvDrivesCard";
import { MakemkvDriveDetailsCard } from "./MakemkvDriveDetailsCard";
import { MakemkvFirmwareCard } from "./MakemkvFirmwareCard";
import { MakemkvRawCard } from "./MakemkvRawCard";
import { MakemkvRegCard } from "./MakemkvRegCard";
import { MakemkvSettingsCard } from "./MakemkvSettingsCard";

export interface MakeMkvToolsPanelProps {
  /** 跳转到「运行环境」页（MakeMKV 缺失/依赖引导）。 */
  onGoToDeps?: () => void;
}

/**
 * MakeMKV 工具分区。
 *
 * 分区顺序：光驱与驱动器详情、全局开关、固件维护、注册码与原始命令。
 * 每区带 `adv-makemkv-*` 锚点，供 AdvancedPanel 左侧节点条跳转/高亮。
 */
export function MakeMkvToolsPanel({ onGoToDeps }: MakeMkvToolsPanelProps) {
  const toast = useToast();
  const { features } = useHostCapabilities();
  const mountedRef = useRef(true);
  const [drivesResult, setDrivesResult] = useState<MakemkvCliDrivesDto | null>(
    // R87 W-PageState：先用切页前的隐藏 list 结果占位，进入页面后仍会立即重新枚举一次
    // （不把缓存当成最新结果；枚举失败时用户仍能看到上次的驱动器摘要）。
    () => makemkvDrivesCache.last?.result ?? null,
  );
  const [drivesBusy, setDrivesBusy] = useState(false);
  const [drivesError, setDrivesError] = useState<string | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const refreshDrives = useCallback(
    async (source: ToastSource = "system"): Promise<MakemkvCliDrivesDto | null> => {
      setDrivesBusy(true);
      setDrivesError(null);
      try {
        const dto = await makemkvCliDrives();
        if (!mountedRef.current) return null;
        setDrivesResult(dto);
        // R87 W-PageState：缓存最近一次成功的隐藏 list 摘要（只读、切页后恢复用）。
        makemkvDrivesCache.last = { result: dto, at: new Date() };
        return dto;
      } catch (error) {
        if (!mountedRef.current) return null;
        const raw = toErrorMessage(error);
        setDrivesError(raw);
        // 进入页面自动枚举 → system（常驻）；用户点「刷新光驱列表」/「获取光驱信息」→ user（可消失）。
        toast.pushError(tr("MakeMKV 光驱列表读取失败"), error, describeMakemkvCliError(raw) ?? undefined, source);
        return null;
      } finally {
        if (mountedRef.current) setDrivesBusy(false);
      }
    },
    [toast],
  );

  // 进入页面自动枚举一次（隐藏 list 只枚举光驱/媒体状态，不读盘片数据）；失败可手动重试。
  useEffect(() => {
    void refreshDrives("system");
  }, [refreshDrives]);

  const drives = drivesResult?.drives ?? [];
  const driveLetters = makemkvDriveLetters(drives);

  return (
    <div className="panel mkv-tools">
      <div id="adv-makemkv-drives" className="adv-subgroup" aria-label={tr("光驱与驱动器详情")}>
        <MakemkvDrivesCard
          result={drivesResult}
          busy={drivesBusy}
          error={drivesError}
          onRefresh={() => void refreshDrives("user")}
          onDismissError={() => setDrivesError(null)}
        />

        {/* 硬件信息大条：进入页面/刷新列表后自动读取所有可用光驱。 */}
        <MakemkvDriveDetailsCard
          drives={drives}
          onRefreshDrives={() => refreshDrives("user")}
          drivesBusy={drivesBusy}
        />

        {drivesError !== null && driveLetters.length === 0 && (
          <ErrorNote
            title={tr("无法获取可用盘符")}
            message={tr("光驱枚举失败：固件工具仍可手动填写盘符/设备名。")}
            hint={tr("修复 MakeMKV 安装后刷新光驱即可。")}
            onDismiss={() => setDrivesError(null)}
          />
        )}

        {/* R87 W-PageState：枚举失败但恢复了切页前缓存 → 明确标注「可能已过期」。 */}
        {drivesError !== null && drivesResult !== null && (
          <div className="muted" role="note">
            {tr("以上为上次枚举的缓存结果，可能已过期。")}
          </div>
        )}
      </div>

      <div id="adv-makemkv-settings" className="adv-subgroup" aria-label={tr("全局开关")}>
        <MakemkvSettingsCard />
      </div>

      {!features.driveControl && (
        <div className="capability-note">
          {tr("固件维护、注册码与原始命令仅桌面端可用；光驱列表与全局开关仍可查看。")}
        </div>
      )}

      {features.driveControl && (
        <>
          <div id="adv-makemkv-firmware" className="adv-subgroup" aria-label={tr("固件维护")}>
            <MakemkvFirmwareCard drives={drives} onGoToDeps={onGoToDeps} />
          </div>

          <div id="adv-makemkv-reg-raw" className="adv-subgroup" aria-label={tr("注册码与原始命令")}>
            <div id="adv-makemkv-reg">
              <MakemkvRegCard />
            </div>
            <div id="adv-makemkv-raw">
              <MakemkvRawCard />
            </div>
          </div>
        </>
      )}
    </div>
  );
}
