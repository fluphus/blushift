import { tr } from "../i18n/text.ts";
import { useCallback, useEffect, useRef, useState } from "react";
import { describeVendorLinkError } from "../lib/deps";
import { openVendorLink, toErrorMessage, vendorLinks } from "../lib/ipc";
import type { VendorLinkKind, VendorLinksEntry } from "../lib/types";
import { useToast } from "../components/Toast";

export interface VendorLinksQuery {
  /** `vendor_links` 快照（null = 尚未加载/加载失败；重试用 `refresh`）。 */
  links: VendorLinksEntry[] | null;
  busy: boolean;
  /** 读取失败原因（`[CODE] 中文说明` 或 IPC 错误文本）。 */
  error: string | null;
  /** 重新读取（只读内存快照，不联网）。 */
  refresh: () => void;
}

/**
 * 读取官方获取入口快照（R75）。
 *
 * 后端 `vendor_links` 是纯内存命令（不联网、不写盘、不访问光驱）；挂载时自动读一次。
 * 串行化/去重与「卸载后不写状态」处理与 `DepsPanel` 现有加载器一致。
 */
export function useVendorLinks(): VendorLinksQuery {
  const [links, setLinks] = useState<VendorLinksEntry[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const busyRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const refresh = useCallback(() => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      setLinks([]);
      return;
    }
    if (busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    void vendorLinks()
      .then((entries) => {
        if (!mountedRef.current) return;
        setLinks(entries);
        setError(null);
      })
      .catch((loadError: unknown) => {
        if (!mountedRef.current) return;
        setError(toErrorMessage(loadError));
      })
      .finally(() => {
        busyRef.current = false;
        if (mountedRef.current) setBusy(false);
      });
  }, []);

  useEffect(() => {
    refresh();
  }, [refresh]);

  return { links, busy, error, refresh };
}

/**
 * 「打开官方链接」回调（R75）：调用后端 `open_vendor_link`（HTTPS + 域名白名单 +
 * 系统默认浏览器）并把结果/错误统一 toast。
 *
 * **只打开页面，不下载/不安装**；打开失败时提示改用界面上的「复制链接」手动打开。
 */
export function useVendorLinkOpen(): (componentId: string, kind: VendorLinkKind) => void {
  const toast = useToast();
  return useCallback(
    (componentId: string, kind: VendorLinkKind) => {
      void openVendorLink(componentId, kind)
        .then((result) => {
          toast.push({
            source: "user",
            kind: "success",
            title: tr("官方获取入口"),
            message: result.message,
            autoDismissMs: 6000,
          });
        })
        .catch((openError: unknown) => {
          toast.pushError(
            tr("打开官方链接失败"),
            openError,
            describeVendorLinkError(toErrorMessage(openError)) ?? undefined,
            "user",
          );
        });
    },
    [toast],
  );
}
