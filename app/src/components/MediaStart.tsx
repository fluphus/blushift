import type { ReactNode } from "react";

const ICONS = {
  video: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0ZM15 12a3 3 0 1 1-6 0 3 3 0 1 1 6 0ZM6 12a6 6 0 0 1 6-6",
  cd: "M9 17V5l11-2v12M9 9l11-2M9 17a3 2.5 0 1 1-6 0 3 2.5 0 1 1 6 0Zm11-2a3 2.5 0 1 1-6 0 3 2.5 0 1 1 6 0Z",
  ps: "M7.2 6h9.6c2 0 3.3 1.6 3.8 4l1.3 6.6c.5 2.6-2 3.6-3.6 2L15 15H9l-3.3 3.6c-1.6 1.6-4.1.6-3.6-2L3.4 10c.5-2.4 1.8-4 3.8-4ZM6 10.5h4m-2-2v4M15 11h.3M17.5 9.5h.3",
  localMedia: "M2 7.5V6a2 2 0 0 1 2-2h5l2 2h9a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V7.5Zm0 2h20",
  back: "m10 5-7 7 7 7M3 12h18",
  refresh: "M20.5 9A8.6 8.6 0 1 0 21 14M20.5 3v6h-6",
  more: "m5 9 7 7 7-7",
  image: "M5 4h14a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2ZM3 17l5-5 4 4 4-5 5 6M14 8a1 1 0 1 1-2 0 1 1 0 0 1 2 0",
  save: "M12 3v12m-5-5 5 5 5-5M4 15v3a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-3",
  backup: "M3 12l2.4-7a1.5 1.5 0 0 1 1.4-1h10.4a1.5 1.5 0 0 1 1.4 1L21 12m-16 0h14a2 2 0 0 1 2 2v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4a2 2 0 0 1 2-2ZM7 16h.5M13 16h4",
};

export function MediaIcon({ kind, small = false }: { kind: keyof typeof ICONS; small?: boolean }) {
  const size = small ? 15 : 18;
  return (
    <svg className={"media-icon-" + kind} width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor"
      strokeWidth={small ? 2 : 1.65} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d={ICONS[kind]} />
    </svg>
  );
}

interface MediaStartProps {
  title: string;
  hint: string;
  children?: ReactNode;
  more?: ReactNode;
}

/** The first choice for a source, before any task or options are shown. */
export function MediaStart({ title, hint, children, more }: MediaStartProps) {
  return (
    <section className="media-start">
      <header className="media-start-info">
        <h1 title={title}>{title}</h1>
        {hint && <p>{hint}</p>}
      </header>
      {children && <div className="media-start-actions">{children}</div>}
      {more && <div className="media-start-more">{more}</div>}
    </section>
  );
}
