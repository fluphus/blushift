import { tr } from "../i18n/text.ts";
import { MAKEMKV_MIN_VERSION, makemkvProbeState } from "../lib/deps";
import type { ProbeRow } from "../lib/probe";
import type { VendorLinkKind, VendorLinksEntry } from "../lib/types";
import { VendorLinkActions } from "./VendorLinkActions";

export interface MakeMkvGuideBannerProps {
  /** MakeMKV 的官方链接条目（`vendor_links` 的 `makemkv` 项；null = 尚未加载）。 */
  entry: VendorLinksEntry | null;
  /** `probe_environment` 结果（用于拿 MakeMKV 当前状态/版本）。 */
  probe: ProbeRow[] | null;
  probeBusy: boolean;
  /** 重新检测 MakeMKV。 */
  onRedetect: () => void;
  /** 打开官方链接（后端 `open_vendor_link`；系统默认浏览器）。 */
  onOpenLink: (componentId: string, kind: VendorLinkKind) => void;
}

/**
 * 光盘页 MakeMKV 缺失/版本过低引导（R75）。
 *
 * 只在 MakeMKV **缺失或版本过低**时由父组件渲染：
 * 「获取 MakeMKV（官方页面）」+ 官方直链复制 + 官方 SHA 校验文件 + 「重新检测」。
 * 文案保留 beta 60 天与管理员权限提示。
 */
export function MakeMkvGuideBanner({
  entry,
  probe,
  probeBusy,
  onRedetect,
  onOpenLink,
}: MakeMkvGuideBannerProps) {
  const state = makemkvProbeState(probe);
  const outdated = state === "outdated";
  let currentVersion: string | null = null;
  if (probe !== null) {
    for (const row of probe) {
      if (row.kind === "structured" && row.id === "makemkv") {
        currentVersion = row.version;
        break;
      }
    }
  }

  return (
    <section className="card vendor-guide-banner" aria-label={tr("MakeMKV 获取引导")}>
      <div className="card-head">
        <h2 className="card-title">
          {outdated
            ? tr("MakeMKV 版本过低（需 ≥ v{0}）", MAKEMKV_MIN_VERSION)
            : tr("未检测到 MakeMKV")}
        </h2>
        <div className="card-head-actions">
          <span className="card-meta">
            {currentVersion !== null ? tr("当前版本 v{0}", currentVersion) : tr("当前未检测到版本")}
          </span>
          <button
            type="button"
            className="btn small"
            onClick={onRedetect}
            disabled={probeBusy}
            aria-label={tr("重新检测 MakeMKV 安装状态")}
            title={tr("重新检测 MakeMKV")}
          >
            {probeBusy ? tr("检测中…") : tr("重新检测")}
          </button>
        </div>
      </div>

      <p className="deps-explain">
        {tr("MakeMKV 为第三方软件，需自行从官方页面安装（beta 试用 60 天，安装需管理员权限）。安装后点「重新检测」。")}
      </p>

      {entry === null ? (
        <div className="hint-line" role="note">
          {tr("官方链接尚未加载，可稍后重试。")}
        </div>
      ) : (
        <VendorLinkActions
          entry={entry}
          kinds={["vendorPage", "downloadUrl", "checksumUrl"]}
          onOpen={onOpenLink}
          labelPrefix="MakeMKV"
        />
      )}
    </section>
  );
}
