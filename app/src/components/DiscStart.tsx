import { tr } from "../i18n/text.ts";
import { MEDIA_MODES, type OpticalMediaMode } from "../lib/opticalMedia";
import type { DiscInfoDto } from "../lib/types";
import { MediaIcon, MediaStart } from "./MediaStart";

interface DiscStartProps {
  connected: boolean;
  searching: boolean;
  hasDisc: boolean;
  probing: boolean;
  blocked?: string;
  disc: DiscInfoDto | null;
  error: string | null;
  onIdentify: () => void;
  onRefresh: () => void;
  onOpenLocal: () => void;
  onChoose: (mode: OpticalMediaMode) => void;
}

function describe({ connected, searching, hasDisc, probing, blocked, disc, error }: DiscStartProps) {
  if (!connected) return searching
    ? [tr("正在查找光驱…"), ""]
    : [tr("未找到光驱"), tr("连接光驱后刷新，也可以打开本地文件。")];
  if (probing) return [tr("正在识别光盘…"), ""];
  if (blocked) return [tr("光驱正在使用中"), blocked];
  if (disc?.kind === "blankMedia") return [tr("这是空白光盘"), tr("请换一张有内容的光盘。")];
  if (disc || error) return [tr("未能识别光盘类型"), tr("请检查光盘是否放好，或手动选择类型。")];
  if (hasDisc) return [tr("检测到光盘"), tr("请重新识别，或手动选择光盘类型。")];
  return [tr("请放入光盘"), tr("支持影碟、音乐 CD 和 PlayStation 游戏盘。")];
}

/** 空托盘只提示放盘，不能判断盘型时才在首页展开人工入口。 */
export function DiscStart(props: DiscStartProps) {
  const { connected, searching, probing, blocked, disc, error, onIdentify, onRefresh, onChoose } = props;
  const [title, hint] = describe(props);
  const detail = error || (disc?.kind === "unknown" && disc.detail);
  const needHelp = connected && !probing && !blocked && disc?.kind !== "blankMedia" &&
    (disc || error || props.hasDisc);
  return (
    <div className="disc-start bs-fit-pane" aria-live="polite">
      <MediaStart title={title} hint={hint} more={needHelp && (
        <>
          <div className="disc-types" role="group" aria-label={tr("手动选择光盘类型")}>
            <span>{tr("手动选择")}</span>
            {MEDIA_MODES.map(({ id, label }) => (
              <button key={id} type="button" onClick={() => onChoose(id)}>
                <MediaIcon kind={id} />{label}
              </button>
            ))}
          </div>
          {detail && <details><summary>{tr("识别详情")}</summary>{detail}</details>}
        </>
      )}>
        {!connected && !searching && <>
          <button type="button" className="btn primary" onClick={onRefresh}>{tr("刷新光驱")}</button>
          <button type="button" className="btn" onClick={props.onOpenLocal}>{tr("打开本地文件")}</button>
        </>}
        {needHelp && (
          <button type="button" className="btn primary" onClick={onIdentify}
            title={tr("识别光盘类型与容量，首次可能需要管理员权限")}>
            {disc || error ? tr("重新识别光盘") : tr("识别光盘")}
          </button>
        )}
      </MediaStart>
    </div>
  );
}
