import { tr } from "../i18n/text.ts";

/** Keep the original engine or tool output available next to localized task state. */
export function TaskDetails({ message }: { message: string | null | undefined }) {
  if (!message) return null;
  return (
    <details className="task-details">
      <summary>{tr("查看原始信息")}</summary>
      <div dir="auto">{message}</div>
    </details>
  );
}
