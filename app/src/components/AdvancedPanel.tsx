import { useCallback, useEffect, useRef, useState } from "react";
import { chooseLanguage, type LanguageChoice } from "../i18n/locale";
import { useLanguage } from "../i18n/useLanguage";
import { tr } from "../i18n/text.ts";
import type { Appearance } from "../lib/appearance";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { MakeMkvToolsPanel } from "./makemkv/MakeMkvToolsPanel";
import { MpvAdvancedSettings } from "./MpvAdvancedSettings";
import { WebUiSettingsCard } from "./WebUiSettingsCard";

export interface AdvancedPanelProps {
  appearance: Appearance;
  onAppearanceChange: (value: Appearance) => void;
  onGoToHardware?: () => void;
  /** 跳转到「运行环境」页（依赖探测 / 安装状态 / 许可说明）。 */
  onGoToDeps?: () => void;
  /** 打开顶栏运行日志弹窗（排障入口，与顶栏「日志」按钮同一弹窗）。 */
  onOpenLogs?: () => void;
}

interface AdvSectionNode {
  /** 页面内稳定锚点 id（与 MakeMkvToolsPanel / 本页 section 渲染的 id 一一对应）。 */
  id: string;
  /** 左侧节点标题。 */
  label: string;
}

/**
 * 左侧节点快速跳转条的分区清单。
 *
 * 顺序必须与页面内实际 DOM 顺序一致（高亮按「最后一个越过判定线的节点」计算）；
 * id 由 MakeMkvToolsPanel 各卡片分组与本页 section 提供，只用于页内滚动，不改变左侧导航。
 */
const SECTION_NODES: readonly AdvSectionNode[] = [
  { id: "adv-appearance", get label() { return tr("外观"); } },
  { id: "adv-makemkv-drives", get label() { return tr("光驱详情"); } },
  { id: "adv-makemkv-settings", get label() { return tr("全局开关"); } },
  { id: "adv-makemkv-firmware", get label() { return tr("固件维护"); } },
  { id: "adv-makemkv-reg-raw", get label() { return tr("注册码与原始命令"); } },
  { id: "adv-mpv", get label() { return tr("播放器"); } },
  { id: "adv-webui", label: "WebUI" },
  { id: "adv-diagnostics", get label() { return tr("诊断与许可"); } },
];

/** 当前节点判定线：距滚动视口顶部 20% 高度处（上限 180px，避免超高窗口判定线过低）。 */
const ACTIVE_LINE_RATIO = 0.2;
const ACTIVE_LINE_MAX_PX = 180;

/**
 * 「高级设置」页。
 *
 * 本页只放低频、危险或需要专业知识的设置，日常播放/抓取/备份不依赖它：
 * 1. MakeMKV 工具（光驱列表、驱动器详情、全局开关、固件维护、注册码、原始命令）；
 * 2. mpv 高级设置（自定义 mpv / 配置目录 / 附加参数；随包 mpv 仍是默认与兜底）；
 * 3. WebUI / NAS 控制台（本机/局域网/公网绑定、token、启动/停止/打开浏览器；浏览器里是同一套 App 界面）；
 * 4. 诊断、来源与许可入口（运行日志、运行环境、GPL/第三方组件说明）。
 *
 * 页面较长，左侧提供 sticky 节点式快速跳转条：点击滚动到对应锚点（scrollIntoView），
 * 滚动时用 IntersectionObserver + 滚动位置计算高亮当前节点；窄窗口降级为顶部横排/隐藏。
 *
 * 状态：作为 keep-alive page-slot 的一部分，首次访问后常驻挂载；切页只切换 hidden，不卸载。
 * 页内跳转只改变滚动位置与高亮，不改左侧导航、不触发任何 IPC。
 */
export function AdvancedPanel({ appearance, onAppearanceChange, onGoToHardware, onGoToDeps, onOpenLogs }: AdvancedPanelProps) {
  const { choice } = useLanguage();
  const { features } = useHostCapabilities();
  /** 本页滚动容器（FlatTheme：.bs-main > .page-slot > .panel 是实际滚动区域）。 */
  const panelRef = useRef<HTMLDivElement | null>(null);
  const [activeNodeId, setActiveNodeId] = useState<string>(SECTION_NODES[0].id);
  const scrollRafRef = useRef<number | null>(null);

  const syncActiveNode = useCallback(() => {
    const root = panelRef.current;
    if (root === null) return;
    const rootRect = root.getBoundingClientRect();
    if (rootRect.height <= 0) return;
    // 已滚到底：末尾分区可能永远越不过判定线（页面底部空间不足），直接高亮最后一个节点。
    if (root.scrollTop + root.clientHeight >= root.scrollHeight - 2) {
      setActiveNodeId(SECTION_NODES[SECTION_NODES.length - 1].id);
      return;
    }
    const line = rootRect.top + Math.min(ACTIVE_LINE_MAX_PX, rootRect.height * ACTIVE_LINE_RATIO);
    // 取「最后一个顶边越过判定线」的节点；后面的节点尚未进入视口上部，不算当前。
    let next = SECTION_NODES[0].id;
    for (const node of SECTION_NODES) {
      const el = document.getElementById(node.id);
      if (el === null) continue;
      if (el.getBoundingClientRect().top <= line) next = node.id;
      else break;
    }
    setActiveNodeId(next);
  }, []);

  useEffect(() => {
    const root = panelRef.current;
    if (root === null) return;

    // IntersectionObserver：锚点穿越「判定带」时重算当前节点。不直接把 entry.target 当结果，
    // 避免相邻分区同时相交（或快速滚动）时高亮抖动。
    const observer = new IntersectionObserver(syncActiveNode, {
      root,
      rootMargin: "-8% 0px -72% 0px",
      threshold: 0,
    });
    for (const node of SECTION_NODES) {
      const el = document.getElementById(node.id);
      if (el !== null) observer.observe(el);
    }

    // 滚动/缩放补算：IO 只在相交状态变化时回调，平滑滚动过程中的中间节点靠这里保持同步。
    const onScrollOrResize = () => {
      if (scrollRafRef.current !== null) return;
      scrollRafRef.current = window.requestAnimationFrame(() => {
        scrollRafRef.current = null;
        syncActiveNode();
      });
    };
    root.addEventListener("scroll", onScrollOrResize, { passive: true });
    window.addEventListener("resize", onScrollOrResize);
    syncActiveNode();

    return () => {
      observer.disconnect();
      root.removeEventListener("scroll", onScrollOrResize);
      window.removeEventListener("resize", onScrollOrResize);
      if (scrollRafRef.current !== null) {
        window.cancelAnimationFrame(scrollRafRef.current);
        scrollRafRef.current = null;
      }
    };
  }, [syncActiveNode]);

  const jumpToNode = useCallback((id: string) => {
    const el = document.getElementById(id);
    if (el === null) return;
    el.scrollIntoView({ block: "start" });
    // 点击立即高亮目标节点；随后滚动过程中的 IO/滚动补算会继续校正。
    setActiveNodeId(id);
  }, []);

  return (
    <div ref={panelRef} className="panel adv-panel" aria-label={tr("高级工具与设置")}>
      <div className="adv-layout">
        {/* 左侧 sticky 节点快速跳转条：宽屏竖排常驻，窄窗口在 CSS 中降级为顶部横排/隐藏。 */}
        <nav className="adv-rail" aria-label={tr("高级设置导航")}>
          {SECTION_NODES.map((node) => {
            if (
              !features.driveControl &&
              (node.id === "adv-makemkv-firmware" || node.id === "adv-makemkv-reg-raw")
            ) {
              return null;
            }
            const isActive = node.id === activeNodeId;
            return (
              <button
                key={node.id}
                type="button"
                className={isActive ? "adv-rail-node is-active" : "adv-rail-node"}
                aria-current={isActive ? "location" : undefined}
                aria-controls={node.id}
                onClick={() => jumpToNode(node.id)}
              >
                <span className="adv-rail-label">{node.label}</span>
              </button>
            );
          })}
        </nav>

        <div className="adv-content">
          <section id="adv-appearance" className="adv-group-head adv-row">
            <h3 id="appearance-label" className="adv-group-title">{tr("外观")}</h3>
            <div className="bs-rocker bs-rocker-3" role="group" aria-labelledby="appearance-label">
              {([["system", tr("跟随系统")], ["light", tr("浅色")], ["dark", tr("深色")]] as const).map(([value, label]) => (
                <button
                  key={value}
                  type="button"
                  className={appearance === value ? "bs-rocker-seg is-on" : "bs-rocker-seg"}
                  aria-pressed={appearance === value}
                  onClick={() => onAppearanceChange(value)}
                >
                  {label}
                </button>
              ))}
            </div>
          </section>
          <div className="adv-group-head adv-row">
            <label className="adv-group-title" htmlFor="ui-language">{tr("界面语言")}</label>
            <select id="ui-language" value={choice}
              onChange={(event) => chooseLanguage(event.currentTarget.value as LanguageChoice)}>
              <option value="system">{tr("跟随系统")}</option>
              <option value="zh-CN" lang="zh-CN">简体中文</option>
              <option value="en" lang="en">English</option>
              <option value="ja" lang="ja">日本語</option>
            </select>
          </div>
          {!features.driveControl && (
            <div className="capability-note">
              {tr("光驱写入、固件维护和原始命令仅桌面端可用，其余设置与状态仍可查看。")}
            </div>
          )}
          <section id="adv-makemkv" className="adv-group" aria-label={tr("MakeMKV 工具")}>
            <div className="adv-group-head adv-row">
              <h3 className="adv-group-title">{tr("MakeMKV 工具")}</h3>
              <div className="bs-command-actions">
                {onGoToHardware && (
                  <button type="button" className="btn small ghost" onClick={onGoToHardware}>{tr("光驱批量诊断")}</button>
                )}
                {onGoToDeps && (
                  <button type="button" className="btn small ghost" onClick={onGoToDeps}>{tr("查看安装状态")}</button>
                )}
              </div>
            </div>
            <MakeMkvToolsPanel onGoToDeps={onGoToDeps} />
          </section>

          <section id="adv-mpv" className="adv-group" aria-label={tr("mpv 高级设置")}>
            <MpvAdvancedSettings />
          </section>

          <section id="adv-webui" className="adv-group" aria-label={tr("WebUI / NAS 控制台")}>
            <WebUiSettingsCard />
          </section>

          <section id="adv-diagnostics" className="adv-group" aria-label={tr("诊断、来源与许可")}>
            <div className="adv-group-head">
              <div>
                <h3 className="adv-group-title">{tr("诊断、来源与许可")}</h3>
              </div>
            </div>
            <div className="card adv-diagnostics-card">
              <div className="actions">
                {onOpenLogs !== undefined && (
                  <button type="button" className="btn" onClick={onOpenLogs}>
                    {tr("打开运行日志")}
                  </button>
                )}
                {onGoToDeps !== undefined && (
                  <button type="button" className="btn ghost" onClick={onGoToDeps}>
                    {tr("运行环境与组件")}
                  </button>
                )}
              </div>
              <p className="mkv-card-note">
                {tr("Blushift 以")} <code>GPL-3.0-or-later</code> {tr("发布；MakeMKV 为专有软件，需自行安装。")}
              </p>
            </div>
          </section>
        </div>
      </div>
    </div>
  );
}
