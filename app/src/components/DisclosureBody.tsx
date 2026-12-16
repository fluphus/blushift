import { useLayoutEffect, useRef, useState, type ReactNode } from "react";

/** 关闭时立即停止响应键盘和鼠标，默认在过渡结束后卸载，带草稿的表单可以保留。 */
export function DisclosureBody({ id, open, keepMounted, children }: {
  id: string;
  open: boolean;
  keepMounted?: boolean;
  children: ReactNode;
}) {
  const host = useRef<HTMLDivElement>(null);
  const [mounted, setMounted] = useState(open);
  useLayoutEffect(() => {
    if (open) {
      setMounted(true);
      return;
    }
    if (!mounted || keepMounted) return;
    const transitions = host.current?.getAnimations() ?? [];
    if (!transitions.length) {
      setMounted(false);
      return;
    }
    let stale = false;
    void Promise.allSettled(transitions.map((animation) => animation.finished)).then(() => {
      if (!stale) setMounted(false);
    });
    return () => { stale = true; };
  }, [open, mounted, keepMounted]);
  return (
    <div ref={host} className="disclosure-body" id={id} inert={!open} aria-hidden={!open}>
      <div className="disclosure-body-inner">{(open || mounted) && children}</div>
    </div>
  );
}
