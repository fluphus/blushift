import { act, StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "../src/App";
import { chooseLanguage } from "../src/i18n/locale";
import { ToastProvider } from "../src/components/Toast";
import { MkvSplitCard } from "../src/components/MkvSplitCard";
import { DiscMetadata } from "../src/components/DiscMetadata";
import { BangumiScrapeCard } from "../src/components/BangumiScrapeCard";
import { setSelectedDrive } from "../src/lib/selectedDrive";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const main = document.querySelector("main");
const root = createRoot(main);
const calls = [];
const hk = { attempted: false, failed: false, stalled: false, downloading: false };
const titles = [0, 3, 5].map((id) => ({
  id, name: id === 5 ? "特典" : "动画", durationSeconds: id === 5 ? 80 : 1440,
  durationLabel: id === 5 ? "0:01:20" : "0:24:00", sizeBytes: 1010101010,
  chapters: 4, sourceMpls: 100 + id, outputName: "Vol3_t0" + id + ".mkv",
  suspectedFake: false, fakeReasons: [], fakeReports: [], videoStreams: 1, audioStreams: 2,
  subtitleStreams: 1, videoResolution: "1080p", videoCodec: "AVC",
}));
const job = {
  jobId: "synthetic-disc", drive: "F", source: "disc:0", outputDir: "D:/Test", titleCount: 2,
  startedAt: "2026-01-01T00:00:00Z",
};
let finished = false;
let toolsReady = false;
let custom = null;
let seq = 0;
const staleSeason = Promise.withResolvers();
const slowSubject = Promise.withResolvers();
const pendingWrite = Promise.withResolvers();
const subject = {
  id: 10, displayName: "北极星", name: "Polaris", nameCn: "北极星", year: 2026, subjectType: 2, typeLabel: "动画",
  date: "2026-01-02", platform: "OVA", cover: null, coverUrl: null, subjectUrl: "https://bgm.tv/subject/10",
  score: null, rank: null, tags: [], tracks: [], summary: "独立作品",
  infobox: [{ key: "导演", value: "无盘" }, { key: "上映日", value: "2026-01-02" }, { key: "备注", value: "Original" }],
};
const subjectResults = { items: [subject], warnings: [], total: 1 };
const folders = ["D:/Test", "D:/Tools"];
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
window.__TAURI_INTERNALS__ = {
  metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
  transformCallback() { return ++seq; }, unregisterCallback() {},
  async invoke(command, args) {
    if (calls.length > 400) throw new Error("重复调用 " + command);
    calls.push({ command, args });
    switch (command) {
      case "plugin:event|listen": return ++seq;
      case "plugin:event|unlisten": return;
      case "app_info": return { version: "test", platform: "Windows" };
      case "disc_list_drives": return [{ drive: "F", ready: true, mediaPresent: true, label: "动画 Vol.3" }];
      case "disc_lease_snapshot":
      case "probe_environment":
      case "vendor_links": return [];
      case "logs_tail": return { entries: [], total: 0, matched: 0, persistent: false, warning: null };
      case "player_status": return { running: false, logTail: [] };
      case "disc_probe_drive": return { driveLetter: "F", kind: "bluRay", label: "动画 Vol.3",
        detection: "volumeFallback", sizeBytes: 24159191040 };
      case "drive_mode_settings_get": return { playbackSpeed: "quiet" };
      case "makemkv_backup_status": return { active: null, last: null };
      case "disc_probe_status":
      case "cd_job_status": return { active: [], last: [], lastFinished: [] };
      case "disc_list_titles": return {
        drive: "F", discIndex: 0, source: "disc:0", cached: false, elapsedMs: 800,
        disc: { name: "北极星", discType: "Blu-ray", mediaKind: "blu_ray", discId: "TEST", titlesCount: 3 },
        titles, fakeDiagnostics: [], hk, messages: [], diagnostics: [], parser: { parsedLines: 24, unknownLines: 0 },
      };
      case "disc_title_thumbnails": return { frames: [], sessionStarted: false, cancelled: false, elapsedMs: 3,
        source: "F", media: "bd", successFrames: 0, cacheHitFrames: 0, batchId: "cached" };
      case "makemkv_cli_drives": return { drives: [], exitCode: 0, parsedLines: 0 };
      case "chapter_scan": {
        const show = args.mplsId === 100;
        const count = show ? 35 : 10;
        const length = show ? 5957917000000 : 2880000000000;
        return {
          source: args.source, playlistId: String(args.mplsId).padStart(5, "0"), playlistPath: "TEST.mpls",
          iso: false, playlistVersion: "0200", autoSelected: false, playlistsScanned: 1, multiSegment: false,
          playitemCount: 1, totalDurationNs: length, timestampSource: "mpls", seamlessConnection: true,
          playitems: [{ index: 0, clipId: "00001", startNs: 0, inNs: 0, outNs: length, durationNs: length,
            connectionCondition: 1, isMultiAngle: false }],
          chapters: Array.from({ length: count }, (_, index) => ({
            index, startNs: Math.floor(index * length / count), durationNs: Math.floor(length / count),
          })),
          marksTotal: count, marksIgnored: 0, candidates: [], warnings: [],
        };
      }
      case "chapter_mkv_split": {
        const { request } = args;
        return { ...request, jobId: "split-fixture", warnings: [], elapsedMs: 200, message: "已拆分",
          toolPath: "mkvmerge", toolSource: "test", partsSpec: "parts:test",
          outputs: request.segments.map(({ fileName, ranges }, index) => ({
            index, fileName, path: request.outputDir + "/" + fileName, sizeBytes: 121154,
            ...ranges[0], durationNs: 1440000000000, measuredDurationNs: index === 0 ? 1445000000000 : undefined,
          })).reverse(),
        };
      }
      case "tmdb_settings_get": return { apiKeyConfigured: true, language: "zh-CN", settingsPath: "test" };
      case "tmdb_search": return { items: [], total: 0, warnings: [], language: "zh-CN" };
      case "dialog_pick_folder": return folders.shift() ?? "D:/Tools";
      case "makemkv_rip_start": finished = true; return job;
      case "makemkv_rip_status": return { active: [], last: finished ? [{
        ...job, finishedAt: "2026-01-01T00:00:08Z", error: null, ok: true,
        result: {
          ...job, status: "success", hk, warnings: [], removedPartials: [], partialOutputs: [],
          titlesCompleted: 2, titlesTotal: 2, retryRounds: 1, pendingTitles: [],
          titleAttempts: [0, 3].map((titleId) => ({ titleId, attempts: 1, status: "success", reason: null })),
          manifestPath: null, manifestSkippedReason: null, manifestError: null, elapsedMs: 8000,
          outputs: [titles[1], titles[0]].map(({ outputName }) => ({
            path: "D:/Test/" + outputName, fileName: outputName, sizeBytes: 12345678,
          })),
        },
      }] : [] };
      case "bgm_search":
        if (args.keyword === "迟到的结果") return slowSubject.promise;
        if (args.typeFilter === "all") return { ...subjectResults, items: [
          ...[1, 3, 4, 6].map((subjectType) => ({ ...subject, id: 100 + subjectType, subjectType })),
          subject,
        ] };
        return subjectResults;
      case "bgm_subject": return { subject, warnings: [] };
      case "bgm_write_sidecar": return pendingWrite.promise;
      case "bgm_episodes": return args.specials ? {
        subjectId: 10, warnings: [], episodes: [
          { number: 1, episodeType: 1, title: "OVA" }, { number: 1, episodeType: 0, title: "正片" },
          { number: 2, episodeType: 1, title: "幕后" },
        ],
      } : {
        subjectId: 10, warnings: [], episodes: [5, 6, 9].map((number) => ({
          number, episodeType: 0, title: "EP " + number, titleCn: "中文集名" + number,
        })),
      };
      case "tmdb_tv_search": return { items: [{ id: 14, name: "Polaris", year: 2026 }], warnings: [] };
      case "tmdb_tv_details": return { id: 14, seasons: [0, 1, 2].map((seasonNumber) => ({ seasonNumber, episodeCount: 12 })), warnings: [] };
      case "tmdb_tv_season": return args.seasonNumber === 0 ? {
        tvId: 14, seasonNumber: 0, warnings: [], episodes: [1, 2].map((episodeNumber) => ({
          episodeNumber, seasonNumber: 0, name: "番外 " + episodeNumber,
        })),
      } : args.seasonNumber === 1 ? staleSeason.promise : {
        tvId: 14, seasonNumber: 2, warnings: [], episodes: [5, 6].map((episodeNumber) => ({
          episodeNumber, seasonNumber: 2, name: "Season two " + episodeNumber,
        })),
      };
      case "episode_write_nfos": return args.entries.map((entry) => entry.path.replace(".mkv", ".nfo"));
      case "chapter_tool_status": return {
        available: toolsReady, mkvmergeAvailable: toolsReady, configuredDirectory: custom, downloadUrl: "",
        toolPath: "mkvpropedit", mkvmergePath: "mkvmerge", message: "",
        mkvextractAvailable: toolsReady, mkvextractPath: "D:/Tools/mkvextract.exe",
        flacAvailable: true, flacPath: "D:/Audio/flac.exe",
      };
      case "deps_status": return { components: [{ id: "mkvtoolnix", installable: true, sizeBytes: 31729854 }] };
      case "deps_install": toolsReady = true; return { message: "完成" };
      case "chapter_set_tool_directory":
        custom = args.directory;
        return { available: true, mkvmergeAvailable: true, configuredDirectory: custom, toolPath: "mkvpropedit", mkvmergePath: "mkvmerge" };
      default: throw new Error("未模拟的事件 " + command);
    }
  },
};

const events = (command) => calls.filter((e) => e.command === command);
const one = (selector) => main.querySelector(selector);
function check(value, message) {
  if (!value) throw new Error(message + "\n" + main.innerText.slice(0, 850));
}
async function click(selector, text) {
  const button = [...main.querySelectorAll(selector)].find((n) => !n.disabled && n.getClientRects().length &&
    (!text || n.textContent.includes(text)));
  check(button, "未找到 " + (text ?? selector));
  await act(() => button.click());
  if (button.tagName === "SUMMARY") await act(() => button.parentElement.dispatchEvent(new Event("toggle")));
}
async function change(selector, value) {
  const field = one(selector);
  check(field, "缺少控件 " + selector);
  await act(() => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), "value").set.call(field, String(value));
    field.dispatchEvent(new Event(field.tagName === "SELECT" ? "change" : "input", { bubbles: true }));
  });
}

async function escape(field, isComposing = false) {
  await act(() => field.dispatchEvent(new KeyboardEvent("keydown", {
    key: "Escape", bubbles: true, cancelable: true, isComposing,
  })));
}

async function verifyLogSearch() {
  await click(".bs-nav-item[aria-haspopup=dialog]", "日志");
  const selector = ".logs-dialog input[type=search]";
  const input = one(selector);
  const query = () => events("logs_tail").at(-1)?.args.query;
  check(input && !query(), "日志初次打开应显示全部结果");
  input.focus();
  await change(selector, "驱动器");
  await escape(input, true);
  check(input.value === "驱动器" && one(".logs-dialog") && !query(), "取消输入法候选不能清空或关闭日志");
  await act(() => input.form.requestSubmit());
  check(query() === "驱动器", "日志筛选应在提交时生效");
  await escape(input);
  check(input.isConnected && !input.value && !query() && document.activeElement === input, "首次 Esc 只清除筛选");
  await escape(input);
  check(!one(".logs-dialog"), "空搜索框的 Esc 应关闭弹窗");
}

async function verifyEpisodeSearch() {
  const input = one(".episode-lookup input[type=search]");
  const form = input.form;
  const submit = form.querySelector("button[type=submit]");
  const clear = form.querySelector(".bs-search-clear");
  const original = input.value;
  const start = submit.getBoundingClientRect();
  const animated = matchMedia("(prefers-reduced-motion: no-preference)").matches;
  const properties = getComputedStyle(clear).transitionProperty;
  check(animated === (properties.includes("opacity") && properties.includes("transform")),
    "通用按钮样式不能覆盖清空键的缩放和淡入淡出");
  check(original && !clear.disabled && !submit.disabled, "预填关键词也应可清除或提交");
  await act(() => {
    input.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true }));
    form.requestSubmit();
    input.dispatchEvent(new CompositionEvent("compositionend", { bubbles: true }));
  });
  check(!events("bgm_search").length, "输入法确认候选时禁止提交");
  await click(".episode-lookup .bs-search-clear");
  check(!input.value && document.activeElement === input && clear.disabled && submit.disabled &&
    clear.getAttribute("aria-hidden") === "true", "清空后应保留输入焦点，隐藏清除键，禁用空搜索");
  const end = submit.getBoundingClientRect();
  check(start.x === end.x && start.y === end.y && form.scrollWidth <= form.clientWidth + 1,
    "清除按钮显隐时不能挤动提交按钮或溢出");
  await change(".episode-lookup input[type=search]", original);
  check(!events("bgm_search").length, "输入、清空、恢复均不得隐式检索");
}

async function verify() {
  setSelectedDrive("F");
  await act(() => root.render(<StrictMode><App /></StrictMode>));
  await verifyLogSearch();
  const details = "[aria-controls=drive-hardware]";
  const start = one(".media-start-pane .media-start");
  const hardware = one("#drive-hardware");
  check(one(details)?.getAttribute("aria-expanded") === "true" && !hardware.inert &&
    hardware.querySelectorAll(".hw-section").length === 3, "有盘时默认展开光驱、LibreDrive 和光盘三组信息");
  check(start && [...start.querySelectorAll("svg")].every((icon) =>
    icon.closest("button") && icon.getBoundingClientRect().height <= 20), "媒体入口只保留按钮内的小图标");
  const top = start.getBoundingClientRect();
  check(top.bottom <= one(".drive-overview").getBoundingClientRect().top && top.bottom < innerHeight &&
    !one(".bs-optical-hub .card .card"), "媒体主操作应在明细之前且首屏可用，不能套卡片");
  check(!one(".media-disc-label")?.getClientRects().length, "起始页的工具栏不能重复盘名");
  const title = getComputedStyle(start.querySelector("h1"));
  const group = getComputedStyle(hardware.querySelector("h3"));
  const label = getComputedStyle(hardware.querySelector("dt"));
  const value = getComputedStyle(hardware.querySelector("dd:not(.mono, [data-unknown])"));
  check(parseFloat(title.fontSize) > parseFloat(group.fontSize) &&
    +group.fontWeight > +value.fontWeight && +value.fontWeight > +label.fontWeight && label.color !== value.color,
    "盘名、分组、参数值和标签应有明确的排版层次");
  const fields = Object.fromEntries([...hardware.querySelectorAll(".hw-info-cell")]
    .map((node) => [node.querySelector("dt").textContent, node.querySelector("dd").textContent]));
  check(fields["卷标"] === "动画 Vol.3" && fields["识别容量"] === "22.5 GiB" &&
    fields["原始容量"].includes("未读取") && fields["UDF 可见卷空间"].includes("未读取"), "识别到的容量不能混作 SCSI 或 UDF 实测值");
  const probes = events("makemkv_drive_details").length;
  await click(details);
  check(hardware.inert && one(details).getAttribute("aria-expanded") === "false", "有盘也应允许收起详情");
  await click(details);
  check(!hardware.inert && !events("drive_standard_info").length && probes === events("makemkv_drive_details").length,
    "有盘展开不可自动提权或重新读设备");
  await click(".media-start-actions button", "保存视频");
  check(one(".media-disc-label")?.getClientRects().length && !hardware.inert &&
    one(".rip-controls").getBoundingClientRect().bottom < hardware.getBoundingClientRect().top,
    "选择视频时应在工具栏恢复盘名，操作优先，保留硬件详情");
  check(!one(".disc-metadata"), "保存之前不需要匹配资料");
  await change("#disc-rip-output", "D:/Test");
  await click(".rip-output button", "保存 2 个视频");
  check(events("makemkv_rip_start")[0]?.args.request.titleIds.join() === "0,3", "特典不可算作正片");
  check(!one(".bs-rip-row"), "极快的抓取可能只有结果快照，侧栏也要及时释放");
  await click(".disc-metadata .metadata-toggle");
  check(!calls.some(({ command }) => /^(tmdb_|bgm_)/.test(command)), "展开匹配时不得联网");
  const scopes = ".disc-metadata .metadata-head .segmented-control button";
  check([...main.querySelectorAll(scopes)].map((n) => n.textContent).join() === "分集,整部" &&
    !one("[aria-label=分集类型]") && !one(".disc-metadata .card"), "写入范围应独立于作品类型，未选作品前不显示特别篇");
  await verifyEpisodeSearch();
  await click(".episode-lookup button", "搜索");
  await change(".episode-show select", 10);
  await change(".episode-row input[max='99999']", 5);
  check(main.innerText.includes("中文集名5") && main.innerText.includes("中文集名6"), "未预览第 5、6 集");
  check(!events("episode_write_nfos").length, "未确认前不得写入");
  const regular = ".episode-row input[max='9999']";
  const episodeType = "[aria-label=分集类型]";
  check(events("bgm_search")[0]?.args.typeFilter === "anime" && one(episodeType)?.value === "regular",
    "分集应先搜索动画作品，选择后再读正片");
  if (!matchMedia("(forced-colors: active)").matches) {
    for (const item of [one(regular), one(".episode-match select"), one(".episode-show select"), one("#disc-rip-output")]) {
      const css = getComputedStyle(item);
      check(css.borderWidth === "0px" && css.backgroundColor === "rgba(0, 0, 0, 0)", "行内字段不应带外框或填充");
    }
    check(one(".thumb-frame-empty")?.offsetHeight < 50 && !one(".thumb-cell .thumb-frame-ready"),
      "没有预览图时不应留空画框");
  }
  await change(regular, 0);
  check(!one(".episode-match") && !events("bgm_episodes").at(-1).args.specials, "季号不能把正片伪装成特别篇");
  await change(regular, 1);
  await change(episodeType, "specials");
  check(events("bgm_episodes").at(-1).args.specials && !one(regular) &&
    one(".episode-match select").value === "1" && one(".episode-match").innerText.includes("OVA") &&
    one(".episode-match").innerText.includes("S00E01"), "特别篇必须用独立的集表和起始集号");
  await change(episodeType, "regular");
  check(!events("bgm_episodes").at(-1).args.specials && main.innerText.includes("中文集名5") &&
    events("bgm_search").length === 1, "切回正片应恢复集号且无需重搜作品");
  check(getComputedStyle(one(".rip-result").closest(".bs-pane-scroll")).overflowY === "visible",
    "整理分集时保存栏应随内容滚动，不能占用分集表格的高度");
  check(events("bgm_search").length === 1 && one(".episode-match")?.innerText.includes("Vol3_t00.mkv"), "重复检索或文件顺序错误");
  await click(".disc-metadata .metadata-toggle");
  check(one(".metadata-surface .disclosure-body").inert, "收起的资料区应停止接收操作");
  await click(".disc-metadata .metadata-toggle");
  check(one(".episode-row input[max='99999']").value === "5" && events("bgm_search").length === 1,
    "收起再展开应沿用检索结果和起始集");
  await change(".episode-match select", 6);
  check(one(".episode-lookup .btn.primary").disabled, "重复分集必须阻止写入");
  await change(".episode-match select", 9);
  await click(".episode-lookup button", "写入 2 集");
  const first = events("episode_write_nfos")[0]?.args.entries;
  check(first?.[0].path === "D:/Test/Vol3_t00.mkv" && first[0].episode === 9 &&
    first[1].path === "D:/Test/Vol3_t03.mkv" && first[1].episode === 6, "修改后的路径和集数未送到写入命令");
  await change("[aria-label=分集资料来源]", "TMDB");
  await change("[aria-label=分集语言]", "ja");
  await click(".episode-lookup .bs-search-clear");
  check(one("[aria-label=分集资料来源]").value === "TMDB" && one("[aria-label=分集语言]").value === "ja",
    "清除检索词应保留来源及语言");
  await change(".episode-lookup input[type=search]", "北极星");
  await click(".episode-lookup button", "搜索");
  await change(".episode-show select", 14);
  await change("[aria-label='选择季度']", 2);
  await act(() => staleSeason.resolve({ tvId: 14, seasonNumber: 1, warnings: [], episodes: [] }));
  check(main.innerText.includes("Season two 6"), "迟到的第一季覆盖了第二季");
  await click(".episode-lookup button", "写入 2 集");
  const second = events("episode_write_nfos")[1].args.entries;
  check(second[0].season === 2 && second[0].episode === 5 && second[1].episode === 6, "TMDB 季集不符");
  check(!events("tmdb_search").length && !events("tmdb_apply").length, "电视剧不能走电影接口");
  await change("[aria-label=选择季度]", 0);
  check(one(".episode-match").innerText.includes("番外 1") && one(".episode-match").innerText.includes("S00E01") &&
    !one(episodeType) && events("tmdb_tv_search").length === 1, "TMDB 应从同一部剧的第 0 季读取特别篇");
  await click(".episode-lookup button", "写入 2 集");
  check(events("episode_write_nfos").at(-1)?.args.entries.every((item) => item.season === 0), "TMDB 特别篇应写入第 0 季");
  const segment = () => one(".disc-metadata [aria-pressed=true] .segment-highlight");
  const firstTab = segment().getBoundingClientRect();
  await click(scopes, "整部");
  const movement = segment().getAnimations()[0];
  if (matchMedia("(prefers-reduced-motion: reduce), (forced-colors: active)").matches) {
    check(!movement, "减少动画时应直接选中");
  } else {
    check(movement && firstTab.height === 2, "切换写入范围时应移动短下划线");
    movement.pause();
    movement.currentTime = 0;
    const from = segment().getBoundingClientRect();
    check(Math.abs(from.x - firstTab.x) < 1 && Math.abs(from.width - firstTab.width) < 1, "下划线起点与旧选项不符");
    movement.finish();
    const to = segment().getBoundingClientRect();
    check(to.x > from.x && Math.abs(to.width - segment().parentElement.offsetWidth) < 1, "下划线应适配新选项宽度");
  }
  check(one(".tmdb-card input[type=search]")?.value === "北极星" && !one(".episode-match") &&
    !events("tmdb_search").length && !one(".disc-metadata .card"), "切换整部保留片名和来源，不应沿用剧集结果或自动检索");
  await change(".tmdb-card [inputmode=numeric]", "20a6");
  await click(".tmdb-card .bs-search-clear");
  check(one(".tmdb-card [inputmode=numeric]").value === "206" && !events("tmdb_search").length,
    "电影年份仅接收数字，清除片名不得改动年份或触发检索");
  await change(".tmdb-card [inputmode=numeric]", "2026");
  await change(".tmdb-card input[type=search]", "北极星");
  await click(".tmdb-card .bs-search-submit");
  check(events("tmdb_search").at(-1)?.args.year === 2026 && events("tmdb_tv_search").length === 1,
    "整部 TMDB 检索只能走电影接口");
  await change("[aria-label=整部资料来源]", "Bangumi");
  check(one(".bgm-card input[type=search]")?.value === "北极星" && events("bgm_search").length === 1,
    "切换来源保留片名且不自动检索");
  await click(scopes, "分集");
  await click(".episode-lookup .bs-search-submit");
  const searches = events("bgm_search").length;
  await click(scopes, "整部");
  await click(".bgm-results input[type=radio]");
  check(one(".bgm-apply select")?.value === "" && one(".bgm-apply button").disabled &&
    events("bgm_search").length === searches, "独立 OVA 应沿用作品列表，多个视频不能擅自选正片");
  await change(".bgm-apply select", "D:/Test/Vol3_t00.mkv");
  const detailsRead = events("bgm_subject").length;
  for (const [locale, category, director] of [["en", "Anime", "Director"], ["ja", "アニメ", "監督"], ["zh-CN", "动画", "导演"]]) {
    await act(() => chooseLanguage(locale));
    check(one(".bgm-badges .badge").textContent === category, "条目类型按代码本地化");
    const row = one(".bgm-infobox > div:nth-child(2)");
    check(row.querySelector("dt").textContent === director && row.querySelector("dd").textContent === "无盘",
      "按 API 字段选取和排序，只翻译标签，保留原始人名");
    check(one(".bgm-apply select").value === "D:/Test/Vol3_t00.mkv" &&
      events("bgm_search").length === searches && events("bgm_subject").length === detailsRead, "切换语言不得改变目标或重新查询");
  }
  await click(".bgm-apply button");
  check(one(scopes).disabled && one("[aria-label=整部资料来源]").disabled &&
    events("bgm_write_sidecar").at(-1)?.args.outputPath === "D:/Test/Vol3_t00.mkv", "写入期间必须固定范围与目标");
  await act(() => pendingWrite.resolve({ mode: "sidecar", written: [], overwritten: [], cover: { cachePath: null }, warnings: [] }));
  check(!one(scopes).disabled, "写完应恢复范围切换");
  await change("[aria-label='Bangumi 类型过滤']", "movie");
  check(!one(".bgm-results") && !one(".bgm-apply") && events("bgm_search").length === searches &&
    one("[aria-label='Bangumi 类型过滤']").selectedOptions[0].textContent === "真人影视", "三次元过滤需要清掉旧的动画详情");
  await click(".bgm-card .bs-search-submit");
  check(events("bgm_search").at(-1).args.typeFilter === "movie", "真人影视的契约值仍为 movie");
  const toSplit = "button[data-chapter-action=toggle-split][data-mkv-path='D:/Test/Vol3_t00.mkv']";
  await click(toSplit, "无损拆分");
  check(!events("deps_install").length, "工具缺失时不能自行安装");
  await click(".mkv-tool-setup button", "安装 MKVToolNix");
  const request = events("deps_install")[0]?.args;
  check(request?.componentId === "mkvtoolnix" && !request.overrideSha256 && !request.offlineZip, "安装参数有误");
  check(!one(".rip-result .mkv-tool-setup") && one(".mkv-split"), "安装后未刷新或丢失拆集草稿");
  await click("button[data-chapter-action=toggle-card][data-mkv-path='D:/Test/Vol3_t00.mkv']", "曲目命名");
  await click("button[data-chapter-action=manual-scan]");
  await click("button[data-chapter-action=batch-paste]");
  await change(".chapter-ocr-paste textarea", "序曲\n中场\nEncore");
  check(main.innerText.includes("将填入 3 行") && events("chapter_scan").at(-1).args.mplsId === 100,
    "演唱会曲目没有使用选定文件的 MPLS");
  await click(".chapter-ocr-paste button", "填入章节名");
  const toNames = "button[data-chapter-action=toggle-card][data-mkv-path='D:/Test/Vol3_t00.mkv']";
  const useCorrected = "[data-chapter-action=use-reviewed-names]";
  await click('[data-chapter-row="2"] button[title^="排除"]');
  await click(toSplit);
  check(!one(useCorrected), "多章合并时不得猜测章节对应的文件名");
  await click(".mkv-split-presets button", "每章一个文件");
  const firstNames = () => [...main.querySelectorAll(".mkv-split-output-name")].slice(0, 3).map((node) => node.textContent).join("|");
  check(one(".mkv-split-title-select select").value === "0" && one(".mkv-split-config select").value === "number" &&
    firstNames() === "01.mkv|02.mkv|03.mkv", "按原盘分章，使用普通编号，须显式导入标题");
  await click(useCorrected);
  check(firstNames() === "01 - 序曲.mkv|02.mkv|03 - Encore.mkv",
    "按原始时间点取名，跳过被排除的名称，后面的曲目不可上移");
  await change(".mkv-split-title-input", "自定义");
  await click(toNames);
  await change('[data-chapter-row-input="0"]', "校对版");
  await change('[data-chapter-row-input="2"]', "安可");
  await click(toSplit);
  await click(useCorrected);
  check(firstNames() === "01 - 自定义.mkv|02.mkv|03 - 安可.mkv",
    "再次取名只刷新先前导入的名称，不覆盖手改标题");
  await click(".mkv-split-scan");
  check(firstNames() === "01 - 自定义.mkv|02.mkv|03 - 安可.mkv", "同一时间轴重读保留人工纠错");
  await click(".mkv-split-chapters summary");
  await click('[aria-label="在第 1 章与第 2 章之间切分"]');
  check(!one(useCorrected) && !firstNames().includes("自定义") && firstNames().includes("安可"),
    "合并两段时只保留原范围相同的纠错");
  await click('[aria-label="在第 1 章与第 2 章之间切分"]');
  check(firstNames() === "01 - 自定义.mkv|02.mkv|03 - 安可.mkv", "恢复切点后恢复该区间的手改");
  await click("button[data-chapter-action=toggle-split][data-mkv-path='D:/Test/Vol3_t03.mkv']");
  await click(".mkv-split-presets button", "每章一个文件");
  check(!one(".chapter-ocr-row-panel:not([hidden]) " + useCorrected), "同一片盘另一文件不能收到当前校对稿");
  check(!events("chapter_mkv_split").length && !events("chapter_apply").length, "曲目预览不可拆集或写盘");
  await click(".bs-secondary button", "运行环境");
  const tools = one(".deps-ext-item");
  check(tools.textContent.includes("D:/Tools/mkvextract.exe") && tools.textContent.includes("D:/Audio/flac.exe"),
    "运行环境应显示实际使用的 mkvextract 和 flac 路径");
  await click(".deps-ext-item .mkv-tool-setup button", "选择已有目录");
  check(events("chapter_set_tool_directory").length === 1 && !!custom, "已有工具目录未保存");
  await click(".deps-ext-item .mkv-tool-setup button", "恢复自动查找");
  check(custom === null && events("deps_install").length === 1, "恢复发现不应触发下载");
  // 一条 48 分钟的长片，10 章两集。同一份拆分结果既可事后检索，也能沿用命名时的资料。
  const long = { ...titles[0], outputName: "joined.mkv", sourceMpls: 105, durationSeconds: 2880, chapters: 10 };
  for (const prefill of [false, true]) {
    const before = events("bgm_search").length;
    const count = events("episode_write_nfos").length;
    await act(() => root.render(<StrictMode><ToastProvider><MkvSplitCard key={String(prefill)} source="F" sourceReason={null}
      mkvPath="D:/Test/joined.mkv" mkvFileName="joined.mkv" titles={[long]} selected={new Set([0])}
      keywordPrefill="北极星" busy={false} /></ToastProvider></StrictMode>));
    await click(".mkv-split-reco", "每 5 章一集");
    await change(".mkv-split input[id$='-start-episode']", 5);
    check(events("bgm_search").length === before && !one(".split-metadata"), "没有产物时不应主动检索");
    if (prefill) {
      await click(".mkv-split button", "从 Bangumi");
      const keyword = one(".mkv-split-online input[type=search]");
      keyword.focus();
      await escape(keyword);
      check(keyword.isConnected && !keyword.value && document.activeElement === keyword,
        "拆集检索应优先响应 Esc，保留抽屉和焦点");
      await escape(keyword);
      check(!one(".mkv-split-online"), "第二次 Esc 应收起抽屉");
      await click(".mkv-split button", "从 Bangumi");
      await click(".episode-lookup button", "搜索");
      await change(".episode-show select", 10);
      await change("[aria-label='Bangumi 标题语言']", "orig");
      check(one(".mkv-split-online-chip-title")?.innerText === "EP 5", "切换原文标题应只更新预览");
      await change("[aria-label='Bangumi 标题语言']", "cn_first");
      await change("[aria-label=标题匹配方式]", "sequential");
      await change("[aria-label=标题匹配方式]", "by_number");
      await click(".mkv-split-online button", "填入 2 集标题");
      const names = () => [...main.querySelectorAll(".mkv-split-title-input")].map((n) => n.value).join("|");
      await change(".mkv-split input[id$='-start-episode']", 6);
      check(names() === "中文集名6|", "变更起始集应重新按集号匹配，缺集不能套用旧标题");
      await change(".mkv-split-title-input", "我的集名");
      await click("[aria-label='均分 2 集']");
      await click("[aria-label='每 5 章一集']");
      check(names() === "我的集名|", "重复套用相同切点不能丢掉已编辑的标题");
      await change(".mkv-split input[id$='-start-episode']", 5);
      check(names() === "我的集名|中文集名6", "手动填写的标题应保留");
      const template = one(".mkv-split-config select").value;
      await click(".mkv-split-each");
      check(one(".mkv-split-config select").value === "number" && !names().includes("中文集名"),
        "逐章预览不可按集数套用在线标题");
      await click("[aria-label='每 5 章一集']");
      check(one(".mkv-split-config select").value === template &&
        one(".mkv-split input[id$='-start-episode']").value === "5" && names() === "我的集名|中文集名6",
        "返回分集时恢复原集号、模板、手改标题与检索结果");
      await click(".mkv-split-cell-check input");
      check(names() === "中文集名5", "跳过片段后应按新的输出集号匹配");
      await click(".mkv-split-cell-check input");
    }
    await click(".mkv-split-export");
    const divided = events("chapter_mkv_split").at(-1)?.args.request;
    check(!one(".mkv-split-export"), "同一计划已成功导出时不应重复提示导出");
    const resultMeta = [...main.querySelectorAll(".mkv-split-result-meta")].map((n) => n.innerText).join("|");
    check(resultMeta.includes("实际 24:05") && resultMeta.includes("预计 24:00") && resultMeta.includes("计划 0:00:00"),
      "文件头时长与切分计划分开展示，旧后端不标实际时长");
    if (prefill) check(divided.segments[0].fileName.includes("我的集名") &&
      divided.segments[1].fileName.includes("中文集名6"), "文件名与当前分集预览不一致");
    check(divided?.segments.length === 2 && divided.segments[1].ranges[0].startNs === 1440000000000,
      "拆分边界应为第 6 章的开头");
    if (!prefill) {
      await click(".split-metadata .metadata-toggle");
      await click(".episode-lookup button", "搜索");
      await change(".episode-show select", 10);
    }
    check(events("bgm_search").length === before + 1 && events("episode_write_nfos").length === count &&
      one(".episode-match").innerText.includes("中文集名5"), "拆分后不应重复检索或自动写入");
    await click(".split-metadata button", "写入 2 集");
    const written = events("episode_write_nfos").at(-1).args.entries;
    check(written.length === 2 && written.every((item, index) => item.episode === 5 + index &&
      item.path.endsWith(divided.segments[index].fileName) && !item.path.endsWith("joined.mkv")),
      "应按段序号只给拆出的第 5、6 集写资料");
  }
  // 特别篇由所选作品的分集表决定。切点仍来自本地 MPLS。
  const subjectReads = events("bgm_search").length;
  const listings = events("bgm_episodes").length;
  await act(() => root.render(<StrictMode><ToastProvider><MkvSplitCard key="specials" source="F" sourceReason={null}
    mkvPath="D:/Test/joined.mkv" mkvFileName="joined.mkv" titles={[long]} selected={new Set([0])}
    keywordPrefill="北极星" busy={false} /></ToastProvider></StrictMode>));
  const modes = "[aria-label='MKV 切分模式']";
  check(one(modes).hasAttribute("data-underline"), "切分模式应沿用下划线");
  await click(modes + " button", "按片段");
  check(!one(".mkv-split-reco") && !one(".mkv-split-merge") && one(".mkv-split-export").disabled &&
    one(".mkv-split-apply").innerText.includes("添加切点"), "单个原始片段应提示添加切点，禁用无效导出");
  await click(modes + " button", "按章节");
  await click(".mkv-split-reco");
  await change(".mkv-split-config select", "stem_s01e");
  await click(".mkv-split button", "从 Bangumi");
  await click(".episode-lookup button", "搜索");
  await change(".episode-show select", 10);
  await change(episodeType, "specials");
  await click(".mkv-split-online button", "填入 2 集标题");
  check(one(".mkv-split-config input[min='0']").value === "0", "采用特别篇标题应同步第 0 季");
  await click(".mkv-split-export");
  check(events("bgm_search").length === subjectReads + 1 && events("bgm_episodes").length === listings + 2 &&
    one(".split-metadata [aria-label=分集类型]")?.value === "specials", "拆出特别篇后应沿用选中作品的集表");
  await click(".split-metadata button", "写入 2 集");
  const extras = events("episode_write_nfos").at(-1).args.entries;
  check(extras.length === 2 && extras.every((entry, i) => entry.season === 0 && entry.episode === i + 1 &&
    entry.path.includes("S00E0" + (i + 1)) && entry.title === ["OVA", "幕后"][i]), "特别篇文件名与资料必须对应");
  const clip = { fileName: "Movie.mkv", path: "D:/Test/Movie.mkv", slot: 0 };
  let splitPath;
  await act(() => root.render(<StrictMode>
    <DiscMetadata keyword="测试影片" targets={[clip]} disabled={false} onSplit={(path) => { splitPath = path; }} />
  </StrictMode>));
  await click(".metadata-toggle");
  check(one("[aria-label=整部资料来源]")?.value === "TMDB", "单文件默认整部，但允许切到分集");
  await click(scopes, "分集");
  await click(".episode-split-hint button");
  check(splitPath === clip.path && !one(".episode-match"), "连播视频能直接进入当前文件的无损拆分");
  await change("[aria-label=分集资料来源]", "Bangumi");
  await change("[aria-label='Bangumi 类型过滤']", "all");
  await click(".episode-lookup .bs-search-submit");
  check([...one(".episode-show select").options].map((o) => o.value).join() === ",106,10",
    "Bangumi 的书籍、原声带和游戏不能用来匹配视频分集");
  await change("[aria-label='Bangumi 类型过滤']", "anime");
  check(!one(".episode-show"), "改变过滤条件应清空旧结果");
  await change(".episode-lookup input[type=search]", "迟到的结果");
  await click(".episode-lookup .bs-search-submit");
  await click(scopes, "整部");
  await change(".bgm-card input[type=search]", "新的片名");
  await act(() => slowSubject.resolve(subjectResults));
  check(!one(".bgm-results") && one(".bgm-card input[type=search]").value === "新的片名", "旧分集请求不能覆盖新片名");
  await click(".bgm-card .bs-search-submit");
  const before = events("bgm_search").length;
  await click(scopes, "分集");
  check(one(".episode-show select")?.value === "" && events("bgm_search").length === before, "整部转分集可重用作品候选");
  await change(".episode-show select", 10);
  await change("[aria-label=分集类型]", "specials");
  await click(".episode-lookup button", "写入 1 集");
  const entry = events("episode_write_nfos").at(-1).args.entries[0];
  check(entry.season === 0 && entry.episode === 1 && entry.title === "OVA" && entry.path === clip.path,
    "特别篇应只给已选择的单个文件写 S00E01");
  await act(() => root.render(<StrictMode><BangumiScrapeCard mode="music" keywordPrefill="原声带" /></StrictMode>));
  check(!one("[aria-label=整部资料来源]") && one("[aria-label='Bangumi 类型过滤']").value === "music",
    "CD 搜索不能带入影视来源和类型");
  await click(".bgm-card .bs-search-submit");
  check(events("bgm_search").at(-1).args.typeFilter === "music" &&
    events("bgm_search").at(-1).args.keyword === "原声带", "CD 保留音乐筛选");
  await act(() => root.unmount());
}

verify().then(
  () => { document.querySelector("#result").textContent = "PASS"; },
  (error) => { document.querySelector("#result").textContent = error.stack ?? String(error); },
);
