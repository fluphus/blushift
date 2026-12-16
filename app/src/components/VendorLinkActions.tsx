import { labels, tr } from "../i18n/text.ts";
import { useEffect, useRef, useState } from "react";
import { copyText } from "../lib/clipboard";
import {
  VENDOR_LINK_KIND_LABELS,
  copyVendorLinkTitle,
  vendorLinkButtonTitle,
  vendorLinkUrl,
} from "../lib/deps";
import type { VendorLinkKind, VendorLinksEntry } from "../lib/types";
import { useToast } from "./Toast";

export interface VendorLinkActionsProps {
  /** 官方链接条目（`vendor_links` 快照项；null = 尚未加载 → 不渲染）。 */
  entry: VendorLinksEntry | null;
  /** 需要展示的链接种类（按顺序渲染；条目不存在的种类自动跳过）。 */
  kinds: readonly VendorLinkKind[];
  /** 忙碌时禁用（打开/复制都不影响设备，禁用仅为一致体验）。 */
  disabled?: boolean;
  /** 打开官方链接（父组件调用后端 `open_vendor_link` 并负责错误 toast）。 */
  onOpen: (componentId: string, kind: VendorLinkKind) => void;
  /** 无障碍标签前缀（如「MakeMKV」/「WebView2」）。 */
  labelPrefix: string;
  /**
   * compact：依赖卡片内嵌形态（小按钮一行 + URL 默认折叠）。
   *
   * - 只显示来源包官方入口，不占首屏过长（URL 收进 `<details>`）；
   * - 与完整形态一样只「打开系统浏览器 / 复制链接」，**不下载、不安装**。
   */
  compact?: boolean;
}

/** compact 形态的按钮短标签（完整种类说明仍在 aria-label/title/展开区）。 */
const COMPACT_OPEN_LABELS: Record<VendorLinkKind, string> = labels({
  vendorPage: "官网",
  downloadPage: "下载页",
  downloadUrl: "下载",
  checksumUrl: "校验文件",
});

/**
 * 官方获取入口按钮组（R75）：每个链接一行 = 「打开」+「复制链接」+ 只读 URL。
 *
 * - 只调用父组件的 `onOpen`（后端白名单 + 系统默认浏览器），**不下载/不安装**；
 * - 复制成功用按钮「已复制」+ toast 提示；
 * - 每个按钮都有 `aria-label` / `title`（含完整 URL 说明）；
 * - `compact`（依赖卡片内嵌）：小按钮一行 + URL 收进 `<details>`，避免卡片首屏过长。
 */
export function VendorLinkActions({
  entry,
  kinds,
  disabled = false,
  onOpen,
  labelPrefix,
  compact = false,
}: VendorLinkActionsProps) {
  const toast = useToast();
  const [copiedKind, setCopiedKind] = useState<VendorLinkKind | null>(null);
  const timerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    },
    [],
  );

  if (entry === null) return null;
  const visibleKinds = kinds.filter((kind) => vendorLinkUrl(entry, kind) !== null);
  if (visibleKinds.length === 0) return null;
  /** 已过滤掉「该组件没有的链接种类」的实际可展示项。 */
  const visible: { kind: VendorLinkKind; url: string }[] = [];
  for (const kind of visibleKinds) {
    const url = vendorLinkUrl(entry, kind);
    if (url !== null) visible.push({ kind, url });
  }
  if (visible.length === 0) return null;

  const copyLink = (kind: VendorLinkKind, url: string) => {
    const label = VENDOR_LINK_KIND_LABELS[kind];
    void copyText(url).then((ok) => {
      setCopiedKind(kind);
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => {
        timerRef.current = null;
        setCopiedKind(null);
      }, 2000);
      toast.push({
        source: "user",
        kind: ok ? "success" : "error",
        title: tr("复制官方链接"),
        message: ok
          ? tr("已复制{0} URL：{1}", label, url)
          : tr("复制失败：请手动选中并复制{0} URL：{1}", label, url),
        autoDismissMs: ok ? 4000 : null,
      });
    });
  };

  /**
   * 依赖卡片内嵌的 compact 形态（R75 扩展）：只占一行小按钮 + 可折叠 URL。
   *
   * - 主行只有「官网 / 下载页 / 下载 / 校验文件」入口（点击只打开系统默认浏览器）；
   * - URL 收进 `<details>`（默认不占首屏高度），展开后可逐条复制；
   * - **不提供任何下载/安装动作**（下载交给用户点击后在浏览器/官方页面自行完成）。
   */
  if (compact) {
    return (
      <div
        className="vendor-link-actions"
        role="group"
        aria-label={tr("{0}官方获取入口", labelPrefix)}
      >
        <div className="vendor-link-row">
          {visible.map(({ kind }) => (
            <button
              key={kind}
              type="button"
              className="btn small"
              disabled={disabled}
              aria-label={tr("{0}：打开{1}", labelPrefix, VENDOR_LINK_KIND_LABELS[kind])}
              title={vendorLinkButtonTitle(entry, kind) ?? tr("打开{0}", VENDOR_LINK_KIND_LABELS[kind])}
              onClick={() => onOpen(entry.componentId, kind)}
            >
              {COMPACT_OPEN_LABELS[kind]}
            </button>
          ))}
        </div>
        <details className="vendor-link-compact-urls" style={{ marginTop: 2 }}>
          <summary className="card-meta" title={tr("展开查看官方链接")}>
            {tr("查看官方 URL")}
          </summary>
          {visible.map(({ kind, url }) => (
            <div className="vendor-link-row" key={kind}>
              <span className="card-meta">{VENDOR_LINK_KIND_LABELS[kind]}</span>
              <span className="vendor-link-url mono" title={url}>
                {url}
              </span>
              <button
                type="button"
                className="btn small ghost"
                disabled={disabled}
                aria-label={tr("{0}：复制{1} URL", labelPrefix, VENDOR_LINK_KIND_LABELS[kind])}
                title={copyVendorLinkTitle(kind)}
                onClick={() => copyLink(kind, url)}
              >
                {copiedKind === kind ? tr("已复制") : tr("复制")}
              </button>
            </div>
          ))}
        </details>
      </div>
    );
  }

  return (
    <div
      className="vendor-link-actions"
      role="group"
      aria-label={tr("{0}官方获取入口", labelPrefix)}
    >
      {visibleKinds.map((kind) => {
        const url = vendorLinkUrl(entry, kind);
        if (url === null) return null;
        const label = VENDOR_LINK_KIND_LABELS[kind];
        const copied = copiedKind === kind;
        return (
          <div className="vendor-link-row" key={kind}>
            <button
              type="button"
              className="btn small"
              disabled={disabled}
              aria-label={tr("{0}：打开{1}", labelPrefix, label)}
              title={vendorLinkButtonTitle(entry, kind) ?? tr("打开{0}", label)}
              onClick={() => onOpen(entry.componentId, kind)}
            >
              {kind === "vendorPage" ? tr("获取 {0}（{1}）", labelPrefix, label) : label}
            </button>
            <button
              type="button"
              className="btn small ghost"
              disabled={disabled}
              aria-label={tr("{0}：复制{1} URL", labelPrefix, label)}
              title={copyVendorLinkTitle(kind)}
              onClick={() => copyLink(kind, url)}
            >
              {copied ? tr("已复制") : tr("复制链接")}
            </button>
            <span className="vendor-link-url mono" title={url}>
              {url}
            </span>
          </div>
        );
      })}
    </div>
  );
}
