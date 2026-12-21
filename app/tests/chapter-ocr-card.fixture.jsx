import { act } from "react";
import { chooseLanguage } from "../src/i18n/locale";
import { createRoot } from "react-dom/client";
import { ChapterDraftScope } from "../src/components/ChapterDraftScope";
import { MkvSplitCard } from "../src/components/MkvSplitCard";
import { ChapterOcrCard } from "../src/components/ChapterOcrCard";
import { HostCapabilitiesProvider } from "../src/lib/hostCapabilities";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const surface = document.querySelector("main");
const root = createRoot(surface);
const calls = [];
const replies = new Map();
const notices = [];
const statuses = [];
const imageData = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aZ1sAAAAASUVORK5CYII=";
const cacheShot = "/data/Blushift/cache/chapter-menu/menu.png";
const first = { id: 0, sourceMpls: 101, sourceMplsRaw: "00101.mpls", chapters: 3, durationLabel: "0:30:00", name: "EP1", outputName: "Episode1.mkv" };
const other = { ...first, id: 5, sourceMpls: 110, sourceMplsRaw: "00110.mpls", name: "EP10", outputName: "Episode10.mkv" };
const defaults = {
  mkvPath: "/rips/Episode1.mkv",
  mkvFileName: "Episode1.mkv",
  source: "/discA",
  sourceReason: null,
  titles: [first, other],
  selected: new Set([other.id]),
  busy: false,
  onPlayMenu: null,
  menuPlayBusy: false,
  onNotify: (...notice) => notices.push(notice),
  onStatusChange: (status) => statuses.push(status),
  onClose() {},
};

function check(condition, message) {
  if (!condition) throw new Error(message);
}

function defer(command) {
  let resolve;
  let reject;
  const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
  const queue = replies.get(command) ?? [];
  queue.push(promise);
  replies.set(command, queue);
  return { resolve, reject };
}

const seen = (command) => calls.filter((call) => call.command === command).map((call) => call.args);
const last = (command) => seen(command).at(-1);
const action = (name) => surface.querySelector(`[data-chapter-action="${name}"]`);
const targetSelect = () => surface.querySelector('[aria-label="章节命名目标标题"]');
const rowName = (index) => surface.querySelector(`[data-chapter-row-input="${index}"]`);
const buttonByName = (label) => Array.from(surface.querySelectorAll("button")).find((item) => item.textContent.trim() === label);
const textVisible = (text) => surface.textContent.includes(text);

function scan(source, playlist, starts = [0, 9_000_000_000, 29_000_000_000], candidates = []) {
  const playlistId = String(playlist).padStart(5, "0");
  return {
    source, playlistId, playlistPath: `${source}/BDMV/PLAYLIST/${playlistId}.mpls`,
    timestampSource: "mpls", totalDurationNs: 60_000_000_000, warnings: [], candidates, playitems: [],
    chapters: starts.map((startNs, index) => ({ index, startNs, durationNs: 3_000_000_000 })),
  };
}

const embeddedGuide = {
  titleId: 0, kind: "Episode", name: "连播测试", season: 2, episode: 3, endEpisode: 4,
  chapterNames: ["不覆盖片头", "第二章", "第三章", "盘表中场", "", "不覆盖片尾"],
};
const historyProps = (path) => ({
  mkvPath: path, mkvFileName: path.split("/").pop(), source: path, titles: null, guideMatch: embeddedGuide,
});
function embeddedScan(path) {
  return {
    ...scan(path, 0, [0, 9, 16, 29, 37, 52].map((s) => s * 1e9)),
    playlistId: null, playlistPath: path, timestampSource: "mkv",
    embeddedNames: ["内嵌片头", "", "", "", "", "内嵌片尾"],
  };
}

function recognized(imagePath, title) {
  return {
    imagePath, engine: "paddle", engineDetail: "", warnings: [], lines: [],
    candidates: [{ index: 0, name: title, source: "number_label", label: 1, padded: false }],
  };
}

const shot = (path) => ({ path, bytes: 10, flags: "window", playerPid: 1, capturedAtMs: 1 });

window.__TAURI_INTERNALS__ = {
  async invoke(command, args) {
    calls.push({ command, args });
    const pending = replies.get(command)?.shift();
    if (pending) return pending;
    switch (command) {
      case "chapter_ocr_engine_status": return {
        available: true, version: "test", source: "portable", modelDir: "/test", installDir: "/test",
        files: [], missingFiles: [], invalidFiles: [], expectedDownloadBytes: 0, installedBytes: 0,
      };
      case "chapter_tool_status": return { available: true, mkvmergeAvailable: true, downloadUrl: "", message: "" };
      case "host_capabilities": return {
        host: "webui", commands: {}, smbBaseUrl: "",
        features: { menuCapture: false, playback: false, depsInstall: false },
      };
      case "chapter_scan": return /\.mkv$/i.test(args.source)
        ? embeddedScan(args.source) : scan(args.source, args.mplsId ?? 101);
      case "chapter_preview": return imageData;
      case "chapter_preview_window": return;
      case "chapter_apply": return { chaptersWritten: args.chapters.length, message: "测试写入", toolPath: "/test" };
      default: throw new Error("缺少模拟 IPC " + command);
    }
  },
};

async function render(props, key, webUi = false) {
  const card = <ChapterOcrCard key={key} {...defaults} {...props} />;
  await act(() => root.render(webUi ? <HostCapabilitiesProvider>{card}</HostCapabilitiesProvider> : card));
}

async function click(element) {
  check(element, "缺少操作控件");
  await act(() => element.click());
}

async function select(value) {
  await act(() => {
    const element = targetSelect();
    element.value = String(value);
    element.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

async function fill(element, value) {
  check(element, "缺少输入框");
  await act(() => {
    const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(element), "value").set;
    setter.call(element, value);
    element.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function settle(deferred, result) {
  await act(() => { deferred.resolve(result); });
}

async function verifyResultBindingAndReread() {
  await render({ resultTitle: { titleId: first.id, sourceMpls: first.sourceMpls } }, "bound");
  check(targetSelect().value === "0", "应绑定标题 0，且不采用当前勾选的标题");
  check(!Array.from(targetSelect().options).some((item) => item.value === "5"), "已绑定结果不应允许选其它标题");
  await click(action("manual-scan"));
  check(last("chapter_scan").mplsId === 101 && rowName(0), "扫描应使用绑定的 MPLS");
  await fill(rowName(0), "已校对的序章");
  await click(action("manual-scan"));
  check(rowName(0)?.value === "已校对的序章", "同一播放列表重读应保留改名");
  const replacement = { ...first, sourceMpls: 102, sourceMplsRaw: "00102.mpls" };
  await render({ titles: [replacement, other], resultTitle: { titleId: first.id, sourceMpls: 102 } }, "bound");
  check(targetSelect().value === "" && action("manual-scan").disabled, "相同标题 id 的 MPLS 改变时应重新确认");
  check(!rowName(0) && !action("apply"), "MPLS 失效后不能继续使用旧草稿");
  await select(0);
  await click(action("manual-scan"));
  check(last("chapter_scan").mplsId === 102, "明确重新选择后应读取新的 MPLS");
  await render({ titles: [other], resultTitle: null }, "bound");
  check(targetSelect().value === "" && action("manual-scan").disabled && !rowName(0),
    "手选标题从列表消失后不能恢复到任何建议");
}

async function verifyStaleScanAndCapture() {
  const unresolved = { resultTitle: null, titles: [other] };
  await render(unresolved, "unknown");
  const initialScans = seen("chapter_scan").length;
  await click(action("manual-scan"));
  check(targetSelect().value === "" && seen("chapter_scan").length === initialScans, "唯一的其它标题不能自动读取");
  await select(5);
  const oldScan = defer("chapter_scan");
  await click(action("manual-scan"));
  check(last("chapter_scan").source === "/discA", "原扫描应发给原来源");
  await render({ ...unresolved, source: "/discB" }, "unknown");
  await select(5);
  const newScan = defer("chapter_scan");
  await click(action("manual-scan"));
  await settle(oldScan, scan("/discA", 110));
  check(!rowName(0) && action("manual-scan").disabled, "旧扫描不可填行或解锁新扫描");
  await settle(newScan, scan("/discB", 110));
  check(rowName(0) && !action("manual-scan").disabled, "只有当前扫描可以生成草稿");

  await render({ ...unresolved, source: "/discB", titles: [first, other] }, "unknown");
  const shotForRead = defer("chapter_capture_menu");
  await click(action("capture"));
  await settle(shotForRead, shot("/cache/scan-for-ocr.png"));
  const scanForOldTitle = defer("chapter_scan");
  const ocrCalls = seen("chapter_ocr").length;
  await click(action("recognize"));
  await select(0);
  await settle(scanForOldTitle, scan("/discB", 110));
  check(seen("chapter_ocr").length === ocrCalls && action("recognize").disabled,
    "换标题后旧扫描不得继续调用 OCR");

  const oldCapture = defer("chapter_capture_menu");
  await click(action("capture"));
  await select(5);
  await settle(oldCapture, shot("/cache/old.png"));
  check(action("recognize").disabled && !textVisible("/cache/old.png"), "换标题后应忽略在途截图");

  const currentCapture = defer("chapter_capture_menu");
  const oldPreview = defer("chapter_preview");
  await click(action("capture"));
  await settle(currentCapture, shot("/cache/current.png"));
  check(last("chapter_preview").imagePath === "/cache/current.png", "当前截图应请求预览");
  await render({ ...unresolved, source: "/discC" }, "unknown");
  await settle(oldPreview, imageData);
  check(!surface.querySelector(".chapter-ocr-preview-frame img"), "旧来源预览不应在新来源显示");
}

async function verifyStaleOcrAndApply() {
  const target = { resultTitle: { titleId: first.id, sourceMpls: first.sourceMpls } };
  await render(target, "ocr");
  const capture = defer("chapter_capture_menu");
  await click(action("capture"));
  await settle(capture, shot("/cache/ocr.png"));
  const oldOcr = defer("chapter_ocr");
  await click(action("recognize"));
  check(last("chapter_ocr").imagePath === "/cache/ocr.png", "应识别当前截图");
  const otherMkv = { ...target, mkvPath: "/rips/Another.mkv", mkvFileName: "Another.mkv" };
  await render(otherMkv, "ocr");
  const fresh = defer("chapter_scan");
  await click(action("manual-scan"));
  await settle(oldOcr, recognized("/cache/ocr.png", "旧 MKV 的名称"));
  check(!rowName(0) && action("manual-scan").disabled && !textVisible("旧 MKV 的名称"), "旧 OCR 不可填行或结束当前扫描");
  const starts = [0, 13_000_000_000, 32_000_000_000];
  await settle(fresh, scan("/discA", 101, starts));
  const wrongPlaylist = defer("chapter_scan");
  await click(action("manual-scan"));
  await settle(wrongPlaylist, scan("/discA", 110, starts));
  check(!rowName(0) && textVisible("返回的章节时间与当前来源或所选播放列表不一致"),
    "返回错误的 MPLS 时不能保留可写草稿");
  const correctPlaylist = defer("chapter_scan");
  await click(action("manual-scan"));
  await settle(correctPlaylist, scan("/discA", 101, starts));
  await click(surface.querySelector('[data-chapter-row="2"] button[title^="排除"]'));
  await click(action("batch-paste"));
  await fill(surface.querySelector('[aria-label="批量粘贴章节名"]'), "1. 开头\n2. 排除\n3. 终章");
  check(textVisible("将填入 2 行"), "完整列表的填入预览应跳过排除行");
  await click(buttonByName("填入章节名"));
  check(rowName(2)?.value === "终章", "完整列表应保留排除行之后的章节对齐");

  const oldWrite = defer("chapter_apply");
  await click(action("apply"));
  const request = last("chapter_apply");
  check(request.mkvPath === otherMkv.mkvPath && JSON.stringify(request.chapters) ===
    JSON.stringify([{ name: "开头", startNs: starts[0] }, { name: "终章", startNs: starts[2] }]), "写入参数必须来自当前 MKV 的生效草稿");
  await render({ ...otherMkv, source: "/discB" }, "ocr");
  await click(action("manual-scan"));
  check(rowName(0)?.value === "Chapter 1" && action("apply").disabled, "新草稿应等旧写入完成");
  const noticesBefore = notices.length;
  await settle(oldWrite, { chaptersWritten: 2, message: "旧写入成功", toolPath: "/tool" });
  check(!textVisible("旧写入成功") && notices.length === noticesBefore &&
    statuses.at(-1)?.state === "editing" && !action("apply").disabled, "旧写入响应不可覆盖当前状态");
}

async function verifyDirectPlaylistsAndPicker() {
  const props = { titles: null, allowPickTargetMkv: true };
  const discovery = defer("chapter_scan");
  await render(props, "direct");
  const otherDiscovery = defer("chapter_scan");
  await render({ ...props, source: "/discB" }, "direct");
  const playlistOption = (playlistId) => ({ playlistId, fileName: playlistId + ".mpls", totalDurationNs: 1, chapterCount: 3 });
  await settle(discovery, scan("/discA", 101, undefined, [playlistOption("00101")]));
  check(!Array.from(targetSelect().options).some((item) => item.value === "00101"), "旧来源直读候选不能出现");
  await settle(otherDiscovery, scan("/discB", 110, undefined, [playlistOption("00110"), playlistOption("00111")]));
  check(action("manual-scan").disabled, "发现多个播放列表后应显式选择");
  await select("00111");
  await click(action("manual-scan"));
  check(last("chapter_scan").mplsId === "00111" && rowName(0), "直读应使用选中的播放列表");
  const pickedFile = defer("dialog_pick_file");
  await click(action("pick-mkv"));
  await render({ ...props, source: "/discC" }, "direct");
  await settle(pickedFile, "/rips/Stale.mkv");
  check(!textVisible("Stale.mkv") && !rowName(0), "换来源应丢弃旧文件选择与章节草稿");
}

async function verifySplitDiscoveryAndFileAccess() {
  const playlist = (playlistId) => ({ playlistId, fileName: playlistId + ".mpls", totalDurationNs: 60_000_000_000, chapterCount: 3 });
  const direct = { ...defaults, titles: null, allowPickSourceMkv: true };
  const renderSource = async (source) => act(() => root.render(<MkvSplitCard {...direct} source={source} />));
  const picker = () => surface.querySelector(".mkv-split-title-select select");
  const choose = (value) => act(() => {
    picker().value = value;
    picker().dispatchEvent(new Event("change", { bubbles: true }));
  });
  const each = () => surface.querySelector(".mkv-split-each");
  const scanA = defer("chapter_scan");
  await renderSource("/discA");
  await settle(scanA, scan("/discA", 101, undefined, [playlist("00101"), playlist("00102")]));
  check(!each() && !picker().value && surface.querySelector(".mkv-split-scan").disabled, "多播放列表必须先确认");
  const oldSelection = defer("chapter_scan");
  await choose("00102");
  check(last("chapter_scan").mplsId === "00102", "手选播放列表才读取时间轴");
  const scanB = defer("chapter_scan");
  await renderSource("/discB");
  check(last("chapter_scan").source === "/discB" && last("chapter_scan").mplsId == null,
    "不能把上一张盘的播放列表号传给新盘");
  await settle(scanB, scan("/discB", 110, undefined, [playlist("00110"), playlist("00111")]));
  await settle(oldSelection, scan("/discA", 102));
  check(!each() && !picker().value && ![...picker().options].some((option) => option.value === "00102"),
    "换盘后不能接受旧响应");
  const mismatch = defer("chapter_scan");
  await choose("00111");
  await settle(mismatch, scan("/discB", 110));
  check(!each() && textVisible("[MPLS_PLAYLIST_ID_MISMATCH]"), "不接受错配的播放列表");
  await choose("00110");
  check(each() && picker().value === "00110", "允许修正选择");
  const file = defer("dialog_pick_file");
  await click(surface.querySelector(".mkv-split-source button"));
  await renderSource("/discC");
  await settle(file, "/rips/Stale.mkv");
  check(!textVisible("Stale.mkv"), "换盘后不能接收过期文件选择");

  const shared = { ...defaults, resultTitle: { titleId: 0, sourceMpls: 101 } };
  const renderShared = () => act(() => root.render(
    <ChapterDraftScope>
      <ChapterOcrCard {...shared} allowPickTargetMkv />
      <MkvSplitCard {...shared} allowPickSourceMkv />
    </ChapterDraftScope>,
  ));
  const basicTools = defer("chapter_tool_status");
  await renderShared();
  await settle(basicTools, { available: true, mkvmergeAvailable: true, mkvextractAvailable: false, flacAvailable: false });
  check(surface.querySelector(".mkv-split-helpers") && !surface.querySelector(".chapter-ocr-tool-warning"),
    "FLAC 工具缺失仅提示拆分卡，不应影响章节写入");
  await click(action("manual-scan"));
  await click(each());
  const firstTitle = () => surface.querySelector(".mkv-split-title-input");
  const files = () => [...surface.querySelectorAll(".mkv-split-output-name")].map((node) => node.textContent);
  const times = () => [...surface.querySelectorAll(".mkv-split-cell-time")].map((node) => node.textContent);
  await fill(firstTitle(), "序章 Opening {1}");
  const beforeSwitch = files();
  const scans = seen("chapter_scan").length;
  check(beforeSwitch.length === 3 && beforeSwitch[0].includes("序章 Opening {1}"), "三个分段的预览应带上手改标题");
  for (const [locale, label, end] of [["en", "Chapter 1", "End"], ["ja", "チャプター 1", "末尾"], ["zh-CN", "第 1 章", "片尾"]]) {
    await act(() => chooseLanguage(locale));
    await renderShared();
    check(surface.querySelector(".mkv-split-source-label").textContent === label &&
      firstTitle().getAttribute("aria-label").startsWith(label), "章号和无障碍标签应跟随界面语言");
    check(firstTitle().value === "序章 Opening {1}" && files().join("\n") === beforeSwitch.join("\n"), "手改标题与文件名不随界面语言变化");
    check(times().join("\n") === "0:00:00 → 0:00:09\n0:00:09 → 0:00:29\n0:00:29 → " + end, "保留全部切点，只翻译片尾标签");
    check(seen("chapter_scan").length === scans, "切换语言不得重新扫描");
  }
  const submit = () => surface.querySelector(".mkv-split-export");
  check(!submit().disabled && !action("apply").disabled, "两页都已就绪");
  const write = defer("chapter_apply");
  await click(action("apply"));
  check(submit().disabled && surface.querySelector(".mkv-split-source button").disabled, "写章节时不得换文件或拆分");
  await settle(write, { chaptersWritten: 3, message: "已写入", toolPath: "/test" });
  check(!submit().disabled, "写入完成后可拆分");
  const split = defer("chapter_mkv_split");
  await click(submit());
  check(action("apply").disabled && action("pick-mkv").disabled && !rowName(0).disabled, "拆分时允许校对，不可写入或换文件");
  await fill(rowName(0), "序章");
  await act(() => { split.reject("[MKV_SPLIT_CANCELLED] 测试取消"); });
  check(!action("apply").disabled && !action("pick-mkv").disabled && rowName(0).value === "序章", "取消后保留校对并解锁文件");
}

async function verifyWebUiCache() {
  const target = { resultTitle: { titleId: first.id, sourceMpls: first.sourceMpls } };
  const pathInput = () => surface.querySelector('[aria-label="服务器菜单截图路径"]');
  await render(target, "web", true);
  check(textVisible("cache/chapter-menu") && !action("browse-cache"), "WebUI 应提示主机的缓存位置，不提供本机文件选择");
  await fill(pathInput(), "/server/private/outside.png");
  const deniedPreview = defer("chapter_preview");
  await click(buttonByName("使用该截图"));
  await act(() => { deniedPreview.reject("[OCR_INPUT_INVALID] 只允许读取章节菜单截图缓存"); });
  check(action("recognize").disabled && textVisible("只允许读取章节菜单截图缓存"), "缓存外路径不应进入 OCR 流程");
  await fill(pathInput(), cacheShot);
  const stalePreview = defer("chapter_preview");
  await click(buttonByName("使用该截图"));
  await render({ ...target, source: "/discB" }, "web", true);
  await settle(stalePreview, imageData);
  check(action("recognize").disabled && pathInput().value === "", "旧缓存路径校验结果不应被采用");
  await fill(pathInput(), cacheShot);
  await click(buttonByName("使用该截图"));
  const ocr = defer("chapter_ocr");
  await click(action("recognize"));
  check(last("chapter_ocr").imagePath === cacheShot && last("chapter_scan").source === "/discB", "有效缓存截图应使用当前来源");
  const opens = seen("chapter_preview_window").length;
  const originalOpen = window.open;
  const frame = document.createElement("iframe");
  document.body.appendChild(frame);
  const host = frame.contentWindow;
  try {
    window.open = () => null;
    await click(action("popout"));
    check(textVisible("浏览器拦截") && surface.querySelector(".chapter-ocr-preview-frame img"), "阻止弹窗仍能查看原图");
    window.open = (url) => {
      check(url === "", "不得向浏览器地址写入缓存路径");
      return host;
    };
    await click(action("popout"));
    const picture = () => host.document.querySelector(".menu-proof-frame img");
    check(!textVisible("浏览器拦截") && picture()?.src === imageData && seen("chapter_preview_window").length === opens,
      "WebUI 复用已验证的缓存图片，不得调用桌面独立窗口命令");
    const originalPicture = picture();
    for (const [locale, title] of [["en", "Menu Preview"], ["ja", "メニュープレビュー"], ["zh-CN", "菜单预览"]]) {
      await act(() => chooseLanguage(locale));
      check(host.document.documentElement.lang === locale && host.document.title === title + " · Blushift",
        "预览窗的语言和标题应立即同步");
      check(picture() === originalPicture && picture().src === imageData, "切换语言不应重载截图");
    }
    await key(host, "1");
    check(!picture().hasAttribute("data-fit") || !picture().naturalWidth, "原图模式");
    await key(host, "0");
    check(picture().hasAttribute("data-fit"), "自适应模式");
    await act(() => { host.dispatchEvent(new Event("pagehide")); });
    check(!host.document.querySelector(".menu-proof"), "关闭预览应释放浏览器子树");
  } finally {
    window.open = originalOpen;
    frame.remove();
  }
  const cells = ["新章标题", "右侧标题"].map((name, index) => ({ index, name, source: "text", label: null, padded: false }));
  await settle(ocr, {
    ...recognized(cacheShot, "新章标题"), readingOrder: "row-ltr",
    candidates: [...cells, { index: 2, name: "Chapter 3", source: "fallback", label: null, padded: true }],
    layout: { cells, orders: { "row-ltr": [0, 1], "row-rtl": [1, 0], "column-ltr": [0, 1], "column-rtl": [1, 0] } },
  });
  check(rowName(0)?.value === "新章标题", "WebUI 应完成有效截图的章节识别");
  const selectLayout = async (label, value) => act(() => {
    const element = surface.querySelector(`[aria-label="${label}"]`);
    check(element, `缺少 ${label}`);
    element.value = value;
    element.dispatchEvent(new Event("change", { bubbles: true }));
  });
  const requests = seen("chapter_ocr").length;
  await fill(rowName(1), "手动修订");
  await selectLayout("无编号菜单排序", "row-rtl");
  check(rowName(0).value === "右侧标题" && rowName(1).value === "手动修订", "切换方向保留手改标题");
  await selectLayout("本页起始章", "1");
  check(rowName(0).value === "Chapter 1" && rowName(2).value === "新章标题", "改变起始章应移走旧候选");
  await selectLayout("无编号菜单排序", "column-ltr");
  check(rowName(1).value === "手动修订" && rowName(2).value === "右侧标题", "列序与起始章应同时生效");
  check(seen("chapter_ocr").length === requests, "切换顺序不应重新识别");
  await click(action("undo"));
  check(rowName(2).value === "新章标题" && surface.querySelector('[aria-label="无编号菜单排序"]').value === "row-rtl",
    "撤销应同时恢复排序和候选");
  await click(action("redo"));
  const nextShot = cacheShot.replace("menu.png", "page2.png");
  await fill(pathInput(), nextShot);
  await click(buttonByName("更新截图"));
  const nextCells = cells.map((cell) => ({ ...cell, name: `第二页${cell.index + 1}` }));
  const recognizeNext = async () => {
    const pending = defer("chapter_ocr");
    await click(action("recognize"));
    await settle(pending, {
      ...recognized(nextShot, "第二页1"), readingOrder: "row-ltr",
      candidates: [...nextCells, { index: 2, name: "Chapter 3", source: "fallback", label: null, padded: true }],
      layout: { cells: nextCells, orders: { "row-ltr": [0, 1], "row-rtl": [1, 0], "column-ltr": [0, 1], "column-rtl": [1, 0] } },
    });
  };
  await recognizeNext();
  check(textVisible("本页尚未填入") && rowName(0).value === "Chapter 1", "连续空位不足时应等待用户指定起始章");
  await selectLayout("无编号菜单排序", "row-rtl");
  await recognizeNext();
  check(rowName(0).value === "Chapter 1" && rowName(2).value === "右侧标题", "换序或重认不能绕过等待状态");
  await selectLayout("本页起始章", "0");
  check(rowName(0).value === "第二页2" && rowName(1).value === "手动修订" && rowName(2).value === "右侧标题", "指定位置后才填入，保留手改和前页其余标题");
}

const key = (node, value, flags = {}) => act(() => {
  node.dispatchEvent(new KeyboardEvent("keydown", { key: value, bubbles: true, cancelable: true, ...flags }));
});

async function verifyCorrection() {
  const target = { resultTitle: { titleId: first.id, sourceMpls: first.sourceMpls } };
  const shotPath = "/cache/show.png";
  const capture = async (path) => {
    const pending = defer("chapter_capture_menu");
    await click(action("capture"));
    await settle(pending, shot(path));
  };
  const titles = ["Prelude", "Encore", "Middle"];
  const recognize = async (lines = []) => {
    const pending = defer("chapter_ocr");
    await click(action("recognize"));
    await settle(pending, {
      ...recognized(last("chapter_ocr").imagePath, titles[0]), lines: lines.map((text) => ({ text })),
      candidates: titles.map((name, index) => ({ name, index, label: index + 1, padded: false, source: "number_label" })),
    });
  };
  const names = () => [0, 1, 2].map((i) => rowName(i)?.value).join("|");
  const handles = () => [...surface.querySelectorAll(".chapter-name-handle")];
  const moveInput = () => surface.querySelector('[aria-label="移到第几章"]');
  const host = defer("chapter_ocr_engine_status");
  const available = { version: "test", source: "user", compiledIn: true, modelDir: "/test", installDir: "/test",
    files: [], missingFiles: [], invalidFiles: [], expectedDownloadBytes: 31191354, installedBytes: 0 };
  await render(target, "correction");
  await settle(host, { ...available, windowsOcrSupported: true, available: false, missingFiles: ["det", "rec"] });
  await capture(shotPath);
  const lang = surface.querySelector('[aria-label="菜单识别语言"]');
  check(lang && [...lang.options].some((item) => item.value === "ja"), "截图旁应能直接选择日语");
  await act(() => { lang.value = "ja"; lang.dispatchEvent(new Event("change", { bubbles: true })); });
  await click(action("popout"));
  const view = last("chapter_preview_window");
  check(view.action === "open" && view.imagePath === shotPath, "独立窗口应打开本页缓存图");
  await recognize();
  check(last("chapter_ocr").language === "ja" && names() === titles.join("|"), "应按日语识别");
  const ocrCount = seen("chapter_ocr").length;
  const firstInput = rowName(0);
  await fill(firstInput, "待核对 {0} $&");
  for (const [locale, name] of [["en", "Japanese"], ["ja", "日本語"], ["zh-CN", "日语"]]) {
    await act(() => chooseLanguage(locale));
    await render(target, "correction");
    check(lang.isConnected && lang.value === "ja" && lang.selectedOptions[0].textContent === name,
      "界面语言只影响 OCR 选项的显示名");
    check(rowName(0) === firstInput && firstInput.value === "待核对 {0} $&" && seen("chapter_ocr").length === ocrCount,
      "改界面语言不能重置人工校正或重新识别");
  }
  await fill(firstInput, titles[0]);
  await click(handles()[2]);
  await fill(moveInput(), "9");
  await key(moveInput(), "Enter");
  check(moveInput()?.getAttribute("aria-invalid") === "true" && names() === titles.join("|"), "无效序号不改草稿");
  await key(moveInput(), "Escape");
  check(!moveInput() && document.activeElement === rowName(2), "Esc 应取消编号并返回原行");
  await click(handles()[2]);
  await fill(moveInput(), "2");
  await key(moveInput(), "Enter");
  check(names() === "Prelude|Middle|Encore", "直接改号应插入到指定位置");
  await key(rowName(1), "z", { ctrlKey: true });
  check(names() === titles.join("|"), "Ctrl+Z 应撤销改号");
  await key(rowName(1), "z", { ctrlKey: true, shiftKey: true });
  check(names() === "Prelude|Middle|Encore", "应能重做");
  await key(rowName(1), "ArrowUp", { altKey: true, isComposing: true });
  check(names() === "Prelude|Middle|Encore", "IME 组合输入时不应触发排序");
  await key(rowName(1), "ArrowUp", { altKey: true });
  check(names() === "Middle|Prelude|Encore", "Alt 加方向键应移动名称");
  await click(action("undo"));
  await click(surface.querySelector('[data-chapter-row="2"] button[title^="排除"]'));
  check(handles().map((node) => node.textContent.trim()).join() === "1,2", "排除后应连续重编号");
  // 合成指针未注册到系统捕获队列，只有浏览器的 capture API 需要替身，命中测试走真实 DOM。
  const [handle, lastHandle] = handles();
  handle.setPointerCapture = () => {};
  const pointer = async (type, node) => act(() => {
    const rect = node.getBoundingClientRect();
    handle.dispatchEvent(new PointerEvent(type, { bubbles: true, pointerId: 7, isPrimary: true, button: 0,
      clientX: rect.left + rect.width / 2, clientY: rect.top + rect.height / 2 }));
  });
  handle.closest("table").scrollIntoView({ block: "center" });
  await pointer("pointerdown", handle);
  await pointer("pointermove", lastHandle);
  check(surface.querySelector('[data-target="after"]'), "拖动应该有插入指示");
  await key(handle, "Escape");
  await pointer("pointerup", lastHandle);
  check(names() === "Prelude|Middle|Encore", "取消拖动不改变名称");
  await pointer("pointerdown", handle);
  await pointer("pointermove", lastHandle);
  await pointer("pointerup", lastHandle);
  check(names() === "Encore|Middle|Prelude" && rowName(1).disabled, "拖动跳过排除行，排除状态留在原位");
  await fill(rowName(0), "修");
  await fill(rowName(0), "修订版");
  await click(action("undo"));
  check(rowName(0).value === "Encore", "连续键入应一步撤销");
  await click(action("redo"));
  await recognize();
  check(names() === "修订版|Middle|Prelude" && rowName(1).disabled, "重新 OCR 应保留编辑、移位和排除");
  await click(action("apply"));
  check(JSON.stringify(last("chapter_apply").chapters) === JSON.stringify([
    { name: "修订版", startNs: 0 }, { name: "Prelude", startNs: 29000000000 },
  ]), "排除与移动不能修改原时间点");
  await capture("/cache/episodes.png");
  check(last("chapter_preview_window").action === "update" && last("chapter_preview_window").owner === view.owner,
    "重新截图应只更新相同的对照窗");
  await recognize(["EPISODE SELECT", "第 5 話 海 か ら の 手 紙", "第 6 話 列 車"]);
  check(names() === "修订版|Middle|Prelude" && action("apply").disabled && action("use-menu"),
    "选集页不得覆盖旧稿或误写");
  await click(action("use-menu"));
  check(surface.querySelector(".chapter-ocr-raw").open && names() === "修订版|Middle|Prelude",
    "逐条选用时仍不可自动套用章号");
  await act(() => rowName(2).focus());
  await click(surface.querySelectorAll(".chapter-ocr-raw-line")[1]);
  check(rowName(2).value === "第5話海からの手紙", "原文只能填入指定章");
  await click(action("undo"));
  check(names() === "修订版|Middle|Prelude", "原文填入可以撤销");
  await render({ ...target, mkvPath: "/rips/other.mkv" }, "correction");
  check(!rowName(0) && !action("undo") && last("chapter_preview_window").action === "release",
    "切换目标必须清理旧历史与独立预览");

  const linux = defer("chapter_ocr_engine_status");
  await render(target, "linux");
  await settle(linux, { ...available, windowsOcrSupported: false, available: false, missingFiles: ["det", "rec"] });
  await capture(shotPath);
  check(action("install-models") && !surface.querySelector('[aria-label="Windows OCR 语言"]') &&
    !surface.querySelector('[aria-label="菜单识别语言"]') && textVisible("日语、英语和中文") &&
    !seen("chapter_ocr_install_models").length, "Linux 自动显示多语种模型安装入口，不自动联网");
  check(action("recognize").disabled && !action("manual-scan").disabled, "Linux 未装模型仍能手动校对");
  const ready = defer("chapter_ocr_engine_status");
  await click(action("refresh-engine"));
  await settle(ready, { ...available, windowsOcrSupported: false, available: true });
  await recognize(["Episode 05 The Shore", "Episode 06 The Train"]);
  check(!rowName(0) && action("skip-menu") && last("chapter_ocr").engine !== "windows", "Linux 识别英文选集禁止自动填入");
  await click(action("skip-menu"));
  check(names() === "Chapter 1|Chapter 2|Chapter 3", "可以只用时间点");
}

async function verifyAiRecognition() {
  const field = (name) => surface.querySelector('[data-ai="' + name + '"]');
  const selectItem = (element, value) => act(() => {
    check(element, "缺少选择器 " + value);
    element.value = value;
    check(element.value === value, "缺少选项 " + value);
    element.dispatchEvent(new Event("change", { bubbles: true }));
  });
  const capture = async (name) => {
    const pending = defer("chapter_capture_menu");
    await click(action("capture"));
    await settle(pending, shot("/cache/" + name + ".png"));
  };
  const names = () => [0, 1, 2].map((i) => rowName(i)?.value).join("|");
  const target = { resultTitle: { titleId: first.id, sourceMpls: first.sourceMpls } };
  const callsBefore = [seen("chapter_ocr").length, seen("chapter_apply").length];
  const checkLocal = () => check(seen("chapter_ocr").length === callsBefore[0] &&
    seen("chapter_apply").length === callsBefore[1], "AI 不得自动回退本地 OCR 或写入");
  const offline = defer("chapter_ocr_engine_status");
  await render(target, "ai");
  await settle(offline, { source: "portable", compiledIn: false, windowsOcrSupported: false, available: false, version: "test",
    modelDir: "/test", installDir: "/test", files: [], missingFiles: [], invalidFiles: [],
    expectedDownloadBytes: 0, installedBytes: 0 });
  await capture("ai-1");
  check(field("engine")?.value === "auto" && action("recognize").disabled, "AI 默认关，即使没有可用本地模型");
  await selectItem(field("engine"), "ai");
  check(!action("install-models") && !action("refresh-engine") && field("key").type === "password", "切换 AI 不应展示本地安装");
  check(!seen("chapter_ai_models").length && !seen("chapter_ai_ocr").length &&
    action("ai-models").disabled && action("recognize").disabled, "预览和选择 AI 不应联网");
  const fake = "only-for-this-fixture";
  await fill(field("key"), fake);
  const stale = defer("chapter_ai_models");
  await click(action("ai-models"));
  check(Object.keys(last("chapter_ai_models")).join() === "provider", "获取模型不能发送图片或章数");
  await selectItem(field("service"), "openai");
  await settle(stale, [{ id: "wrong-provider", imageInput: true }]);
  check(!field("key").value && !field("models") && !textVisible("wrong-provider") &&
    field("protocol").value === "responses", "切换服务应清空密钥、丢弃旧模型列表");
  await selectItem(field("service"), "anthropic");
  check(field("protocol").value === "anthropic", "Anthropic 预设须选 Messages");
  await selectItem(field("service"), "custom");
  await fill(field("url"), "http://sample.invalid");
  await fill(field("key"), fake);
  check(action("ai-models").disabled && !textVisible(fake), "非本机禁用明文 HTTP");
  await fill(field("url"), "http://127.0.0.1:9999/v1");
  check(!field("key").value && !action("ai-models").disabled, "改地址时必须清除密钥，本机允许空密钥");
  const fail = defer("chapter_ai_models");
  await click(action("ai-models"));
  await act(async () => { fail.reject("[OCR_AI_MODELS] No readable model list"); });
  await fill(field("model"), "local-preview");
  check(textVisible("可手动输入") || !action("recognize").disabled, "获取失败后可手填");
  await selectItem(field("service"), "deepseek");
  await selectItem(field("protocol"), "anthropic");
  await fill(field("key"), fake);
  const loaded = defer("chapter_ai_models");
  await click(action("ai-models"));
  await settle(loaded, [
    { id: "deepseek-flash", imageInput: true },
    { id: "example-text-only", imageInput: false },
    { id: "unknown", imageInput: null },
  ]);
  check(field("models")?.value === "deepseek-flash" && field("models").options[2].disabled &&
    !field("models").options[3].disabled, "应保留已选识图模型，只禁用确认不支持图片的模型");
  await click(action("ai-manual"));
  await fill(field("model"), "example-text-only");
  check(action("recognize").disabled, "手填不应绕过已知模型能力");
  await fill(field("model"), "deepseek-flash");
  await click(action("ai-manual"));
  check(!JSON.stringify(localStorage).includes(fake) && !JSON.stringify(sessionStorage).includes(fake),
    "不得把密钥放入持久化或会话存储");
  check(!seen("chapter_ai_ocr").length && !action("recognize").disabled, "没有本地 OCR 也能使用 AI");
  const page = defer("chapter_ai_ocr");
  await click(action("recognize"));
  const req = last("chapter_ai_ocr");
  check(req.preview === imageData && req.count === 3 && req.provider.apiKey === fake &&
    req.provider.baseUrl === "https://api.deepseek.com/anthropic" && req.provider.protocol === "anthropic" &&
    req.model === "deepseek-flash" && !JSON.stringify(req).includes("/cache/"), "只发当前截图和所选参数");
  check(action("recognize").disabled && field("key").disabled, "发送时禁用重复识别");
  await settle(page, { kind: "chapters", entries: [{ number: 3, title: "Ending" }, { number: 1, title: "夜明けの空" }] });
  check(names() === "夜明けの空|Chapter 2|Ending", "按原章号填入，不压缩漏号");
  await click(action("undo"));
  check(names() === "Chapter 1|Chapter 2|Chapter 3", "整页结果应能一步撤销");
  await click(action("redo"));
  await fill(rowName(0), "保留");
  const bad = defer("chapter_ai_ocr");
  await click(action("recognize"));
  await act(async () => { bad.reject("[OCR_AI_RESULT] Incomplete"); });
  check(names() === "保留|Chapter 2|Ending" && textVisible("本页未填入"), "识别失败必须保留原稿");
  await capture("ai-2");
  const next = defer("chapter_ai_ocr");
  await click(action("recognize"));
  await settle(next, { kind: "chapters", entries: [{ number: null, title: "Interlude" }] });
  check(names() === "保留|Interlude|Ending" && !surface.querySelector('[aria-label="无编号菜单排序"]'),
    "无号标题应进入空位，不虚构布局");
  await selectItem(surface.querySelector('[aria-label="本页起始章"]'), "2");
  check(names() === "保留|Chapter 2|Interlude", "改起始章应移走前一个候选");
  await click(action("undo"));
  check(names() === "保留|Interlude|Ending", "撤销起始章变更");
  await capture("ai-episodes");
  const episodes = defer("chapter_ai_ocr");
  await click(action("recognize"));
  await settle(episodes, { kind: "episodes", entries: [{ number: null, title: "雨の朝" }] });
  check(action("use-menu") && action("apply").disabled && names() === "保留|Interlude|Ending",
    "仅凭模型选集标记也应拦截自动填入");
  await click(action("skip-menu"));
  const pending = defer("chapter_ai_ocr");
  await click(action("recognize"));
  await render({ ...target, source: "/newSource" }, "ai");
  await settle(pending, { kind: "chapters", entries: [{ number: 1, title: "stale" }] });
  check(!rowName(0) && !textVisible("stale"), "旧截图响应不得填到新来源");
  checkLocal();
  await selectItem(field("engine"), "auto");
  await selectItem(field("engine"), "ai");
  check(field("key").value === "" && !field("models"), "退出 AI 不保留密钥或目录");
  check(field("service").value === "deepseek" && field("protocol").value === "anthropic",
    "切换引擎应恢复上次服务和协议");
  await fill(field("model"), "account/vision-private");
  await fill(field("key"), fake);
  const locked = defer("chapter_ai_save_key");
  await click(action("ai-key"));
  check(action("ai-models").disabled && field("key").disabled && field("service").disabled, "保存完成前不得切换服务");
  await act(async () => { locked.reject("[OCR_AI_KEY_STORE] unavailable"); });
  check(textVisible("系统凭据库不可用") && field("key").value === fake && !action("ai-models").disabled,
    "凭据库不可用时可继续用临时密钥");
  const keyRef = "c".repeat(64);
  const save = defer("chapter_ai_save_key");
  await click(action("ai-key"));
  check(last("chapter_ai_save_key").provider.apiKey === fake &&
    !JSON.stringify(last("chapter_ai_save_key")).includes(imageData), "只向系统凭据库提交密钥和服务");
  await settle(save, keyRef);
  check(!field("key").value && action("ai-key").textContent === "移除密钥" &&
    !JSON.stringify(localStorage).includes(fake) && !JSON.stringify(sessionStorage).includes(fake), "保存后立即清空输入框");
  const callCount = seen("chapter_ai_models").length + seen("chapter_ai_ocr").length;
  await render(target, "ai-reopened");
  await click(surface.querySelector('button[aria-controls][title="OCR 引擎与模型设置"]'));
  check(field("engine")?.value === "ai" && field("service").value === "deepseek" &&
    field("protocol").value === "anthropic" && field("model").value === "account/vision-private" &&
    !field("key").value && !action("ai-models").disabled, "重新打开应恢复设置及密钥引用，不能回填密钥");
  check(seen("chapter_ai_models").length + seen("chapter_ai_ocr").length === callCount, "恢复设置不触发请求");
  await selectItem(field("protocol"), "chat");
  check(action("ai-models").disabled && !field("key").value, "其他协议不能复用旧密钥");
  await selectItem(field("service"), "openai");
  check(action("ai-models").disabled, "其他服务不使用本服务的密钥");
  await selectItem(field("service"), "deepseek");
  await selectItem(field("protocol"), "anthropic");
  check(!action("ai-models").disabled && field("model").value === "account/vision-private",
    "切回原服务和协议后恢复模型和已保存的密钥");
  const catalog = defer("chapter_ai_models");
  await click(action("ai-models"));
  check(last("chapter_ai_models").keyRef === keyRef && last("chapter_ai_models").provider.apiKey === null,
    "读取目录只提交密钥引用");
  await settle(catalog, [{ id: "account/vision-private", imageInput: true }]);
  await capture("ai-restored");
  const usingKey = defer("chapter_ai_ocr");
  await click(action("recognize"));
  check(last("chapter_ai_ocr").keyRef === keyRef && last("chapter_ai_ocr").provider.apiKey === null,
    "识别请求同样只提交密钥引用");
  await settle(usingKey, { kind: "chapters", entries: [{ number: 1, title: "Start" }] });
  await fill(field("key"), "session-override");
  const once = defer("chapter_ai_models");
  await click(action("ai-models"));
  check(!last("chapter_ai_models").keyRef && last("chapter_ai_models").provider.apiKey === "session-override" &&
    action("ai-key").textContent === "替换密钥", "临时密钥优先，不覆盖或混用已保存密钥");
  await settle(once, [{ id: "account/vision-private", imageInput: true }]);
  await fill(field("key"), "");
  const denied = defer("chapter_ai_forget_key");
  await click(action("ai-key"));
  await act(async () => { denied.reject("[OCR_AI_KEY_STORE] unavailable"); });
  check(action("ai-key").textContent === "移除密钥" && !action("ai-models").disabled, "删除失败必须保留引用");
  const forget = defer("chapter_ai_forget_key");
  await click(action("ai-key"));
  check(last("chapter_ai_forget_key").keyRef === keyRef && last("chapter_ai_forget_key").provider.apiKey === null,
    "删除只针对当前引用");
  await settle(forget);
  await render(target, "ai-forgotten");
  check(field("engine")?.value === "ai" && field("model").value === "account/vision-private" &&
    !field("key").value && action("ai-models").disabled, "移除后保留模型，未配置密钥时自动展开设置");
  check(!JSON.stringify(localStorage).includes("session-override") && !JSON.stringify(localStorage).includes(keyRef),
    "临时覆盖和已移除引用均不得残留");
  await fill(field("key"), fake);
  const savedAgain = defer("chapter_ai_save_key");
  await click(action("ai-key"));
  await settle(savedAgain, keyRef);
  const missing = defer("chapter_ai_models");
  await click(action("ai-models"));
  await act(async () => { missing.reject("[OCR_AI_KEY_MISSING] not found"); });
  check(textVisible("找不到已保存的密钥") && action("ai-models").disabled &&
    !JSON.stringify(localStorage).includes(keyRef), "在系统中删除的密钥不得继续显示为已保存");
  await render(target, "ai-web", true);
  if (!field("engine")) await click(surface.querySelector('button[aria-controls][title="OCR 引擎与模型设置"]'));
  check(!field("engine").querySelector('[value="ai"]') && !field("key"), "受限的 WebUI 不提供 AI 入口");
  await render(target, "local-before-web");
  const capabilities = defer("host_capabilities");
  await render(target, "web-secure", true);
  const allowed = { available: true };
  await settle(capabilities, {
    host: "webui", commands: {
      chapter_ai_ocr: allowed, chapter_ai_models: allowed, chapter_ai_save_key: allowed, chapter_ai_forget_key: allowed,
    },
    features: { menuCapture: false, playback: false, depsInstall: false },
  });
  if (!field("engine")) await click(surface.querySelector('button[aria-controls][title="OCR 引擎与模型设置"]'));
  check(field("engine").value === "ai" && textVisible("仅此浏览器可复用"), "WebUI 授权后恢复模型，标注存储位置");
  await fill(field("key"), fake);
  const saveWeb = defer("chapter_ai_save_key");
  await click(action("ai-key"));
  await settle(saveWeb, keyRef);
  await fill(field("key"), "new-web-key");
  const swapWeb = defer("chapter_ai_save_key");
  await click(action("ai-key"));
  check(last("chapter_ai_save_key").keyRef === keyRef, "替换时须使用浏览器原引用");
  await settle(swapWeb, keyRef);
  await render(target, "web-reload", true);
  check(!JSON.stringify(localStorage).includes("new-web-key"), "不在浏览器保存明文");
  await fill(surface.querySelector('[aria-label="服务器菜单截图路径"]'), cacheShot);
  await click(buttonByName("使用该截图"));
  const before = seen("chapter_ai_ocr").length;
  const readPage = defer("chapter_ai_ocr");
  await click(action("recognize"));
  for (let attempt = 0; attempt < 30 && seen("chapter_ai_ocr").length === before; attempt++) {
    await act(async () => { await new Promise((done) => setTimeout(done, 10)); });
  }
  const webPage = last("chapter_ai_ocr");
  check(webPage.imagePath === cacheShot && /^[0-9a-f]{64}$/.test(webPage.previewSha256) &&
    !("preview" in webPage) && webPage.keyRef === keyRef && !webPage.provider.apiKey, "浏览器仅发送缓存路径、预览摘要和凭据引用");
  await settle(readPage, { kind: "chapters", entries: [{ number: 1, title: "First web chapter" }] });
  check(rowName(0).value === "First web chapter", "WebUI 识别写入可编辑草稿");
  await click(surface.querySelector('button[aria-controls][title="OCR 引擎与模型设置"]'));
  const removeWeb = defer("chapter_ai_forget_key");
  await click(action("ai-key"));
  await settle(removeWeb);
  await selectItem(field("engine"), "auto");
  await render(target, "after-web");
}

async function verifyEmbeddedMkvAndGuide() {
  const path = "/rips/History.mkv";
  const history = historyProps(path);
  const names = () => [...surface.querySelectorAll("[data-chapter-row-input]")].map((item) => item.value).join("|");
  const writes = seen("chapter_apply").length;
  const requests = seen("chapter_ocr").length;
  const modelRequests = seen("chapter_ai_ocr").length;
  await render(history, "embedded");
  check(last("chapter_scan").source === path && last("chapter_scan").mplsId === null,
    "历史优先直接读取本机 MKV，不传旧播放列表");
  check(!targetSelect() && !action("play-menu") && !action("restart-menu") && !action("capture"),
    "历史不应提供不可用的光盘菜单操作");
  check(names() === "内嵌片头|Chapter 2|Chapter 3|Chapter 4|Chapter 5|内嵌片尾", "内嵌名应逐章保留");
  await fill(rowName(1), "手改");
  await fill(rowName(2), "");
  await render({ ...history, guideMatch: { ...embeddedGuide, chapterNames: ["a", "b"] } }, "embedded");
  check(textVisible("盘表 2 章，时间轴 6 章") && !action("fill-guide-names") && rowName(1).value === "手改",
    "章数冲突时禁用填空，并保留当前草稿");
  await render(history, "embedded");
  check(action("fill-guide-names")?.textContent.includes("（1）"), "已填、手动清空、内嵌名均不计入可填空位");
  await click(action("fill-guide-names"));
  check(names() === "内嵌片头|手改||盘表中场|Chapter 5|内嵌片尾" && textVisible("盘表 · 连播测试"),
    "盘表只补未手改的空位，并注明来源");
  await click(action("undo"));
  check(rowName(3).value === "Chapter 4", "可一步撤销盘表填空");
  await click(action("redo"));
  await click(action("manual-scan"));
  check(rowName(3).value === "盘表中场" && rowName(1).value === "手改", "相同时间轴的重读不能丢失校对");
  check(seen("chapter_ocr").length === requests && seen("chapter_ai_ocr").length === modelRequests &&
    seen("chapter_apply").length === writes, "读取和盘表填空不会触发 OCR、模型请求或写入");
  await click(action("cached-menu"));
  const outside = defer("dialog_pick_file");
  const denied = defer("chapter_preview");
  await click(action("browse-cache"));
  check(last("dialog_pick_file").options.filters[0].extensions.join(",") === "png,jpg,jpeg,webp",
    "仅提供后端支持的截图类型");
  await settle(outside, "/outside/menu.png");
  await act(() => denied.reject("[OCR_INPUT_INVALID] 只允许读取章节菜单截图缓存"));
  check(!action("recognize") && rowName(1).value === "手改" && textVisible("只允许读取章节菜单截图缓存"),
    "桌面浏览同样先做缓存路径校验，选错文件不影响章节校对");
  const pick = defer("dialog_pick_file");
  await click(action("browse-cache"));
  await settle(pick, cacheShot);
  check(last("chapter_preview").imagePath === cacheShot && !action("recognize").disabled,
    "浏览选择的有效截图经预览校验后才可识别");
  await click(action("cached-menu"));
  const cancel = defer("dialog_pick_file");
  const previews = seen("chapter_preview").length;
  await click(action("browse-cache"));
  check(last("dialog_pick_file").options.defaultPath === cacheShot, "浏览下一页时定位到已校验的缓存截图");
  await settle(cancel, null);
  check(seen("chapter_preview").length === previews && !action("recognize").disabled &&
    surface.querySelector('[aria-label="菜单截图路径"]').value === cacheShot, "取消选择保留上一次有效截图");
  const pending = defer("chapter_ocr");
  await click(action("recognize"));
  const cells = Array.from({ length: 6 }, (_, index) => ({
    name: "OCR " + (index + 1), index, label: null, padded: false, source: "text",
  }));
  const forward = [0, 1, 2, 3, 4, 5];
  const reverse = [...forward].reverse();
  await settle(pending, {
    ...recognized(cacheShot, "OCR"), readingOrder: "row-ltr", candidates: cells,
    layout: { cells, orders: { "row-ltr": forward, "row-rtl": reverse, "column-ltr": forward, "column-rtl": reverse } },
  });
  check(names() === "内嵌片头|手改||盘表中场|OCR 5|内嵌片尾" && action("apply").disabled,
    "OCR 可补空，内嵌名、盘表名和手工校正保持原样，空名仍阻止写入");
  await act(() => {
    const selectOrder = surface.querySelector('[aria-label="无编号菜单排序"]');
    selectOrder.value = "row-rtl";
    selectOrder.dispatchEvent(new Event("change", { bubbles: true }));
  });
  check(names() === "内嵌片头|手改||盘表中场|OCR 2|内嵌片尾", "改排序后仅更新 OCR 候选");
  await fill(rowName(2), "补写");
  await key(rowName(3), "ArrowDown", { altKey: true });
  check(names() === "内嵌片头|手改|补写|OCR 2|盘表中场|内嵌片尾", "内嵌时间轴照常支持顺序纠错");
  check(seen("chapter_apply").length === writes, "校对不自动写盘");
  await click(action("apply"));
  const payload = last("chapter_apply");
  check(payload.mkvPath === path && payload.chapters.every((item, index) =>
    item.startNs === embeddedScan(path).chapters[index].startNs && item.name === rowName(index).value),
  "显式写入只提交当前 MKV 的原始章点与校对名");
}

async function verifyEmbeddedStaleReads() {
  const fileA = "/rips/A.mkv";
  const fileB = "/rips/B.mkv";
  const old = defer("chapter_scan");
  await render(historyProps(fileA), "embedded-stale");
  const current = defer("chapter_scan");
  await render(historyProps(fileB), "embedded-stale");
  await settle(old, embeddedScan(fileA));
  check(!rowName(0) && action("manual-scan").disabled, "过期 MKV 扫描不能结束新文件的读取");
  await settle(current, embeddedScan(fileB));
  check(rowName(0) && !action("manual-scan").disabled, "只采用当前 MKV 返回的时间轴");
  await fill(rowName(1), "保留我的校对");
  const unavailable = defer("chapter_scan");
  await click(action("manual-scan"));
  await act(() => { unavailable.reject("[CHAPTER_IO_FAILED] 测试读取失败"); });
  check(rowName(1)?.value === "保留我的校对" && action("apply").disabled && !action("fill-guide-names"),
    "读取失败时保留草稿但暂停写入，不允许对旧时间轴继续应用盘表");
  const updated = defer("chapter_scan");
  await click(action("manual-scan"));
  await settle(updated, { ...embeddedScan(fileB), embeddedNames: ["新片头", "不可覆盖", "第三章已保存", "", "", "内嵌片尾"] });
  check(rowName(0)?.value === "新片头" && rowName(1)?.value === "保留我的校对" &&
    rowName(2)?.value === "第三章已保存" && !action("apply").disabled,
    "重新读取更新未编辑的内嵌名，保留已改内容并恢复写入");
  const wrong = defer("chapter_scan");
  await click(action("manual-scan"));
  await settle(wrong, scan(fileB, 101));
  check(rowName(1)?.value === "保留我的校对" && action("apply").disabled && textVisible("与当前 MKV 不匹配"),
    "拒绝伪装成同一路径的 MPLS 返回，保留原校对供恢复");
  await click(action("manual-scan"));
  await click(action("cached-menu"));
  await fill(surface.querySelector('[aria-label="菜单截图路径"]'), cacheShot);
  await click(buttonByName("使用该截图"));
  const changed = embeddedScan(fileB);
  changed.chapters[2].startNs += 1;
  const ocrCalls = seen("chapter_ocr").length;
  const beforeOcr = defer("chapter_scan");
  await click(action("recognize"));
  await settle(beforeOcr, changed);
  check(seen("chapter_ocr").length === ocrCalls && action("apply").disabled && rowName(1)?.value === "保留我的校对",
    "识别前发现同路径文件时间轴已变，不清掉手改，不继续识别或写入");
  await click(action("manual-scan"));
  check(!action("apply").disabled && rowName(1)?.value === "保留我的校对", "原时间轴重新核实后恢复可写草稿");
  const obsolete = defer("chapter_ocr");
  await click(action("recognize"));
  await render(historyProps(fileA), "embedded-stale");
  await settle(obsolete, { ...recognized(cacheShot, "旧名称"),
    candidates: [{ index: 2, name: "旧名称", source: "number_label", label: 3, padded: false }] });
  check(rowName(2)?.value === "Chapter 3" && rowName(1)?.value === "Chapter 2" && !textVisible("旧名称"),
    "切换历史文件后旧 OCR 响应和校对均不可串用");
  await click(action("cached-menu"));
  const pick = defer("dialog_pick_file");
  const previews = seen("chapter_preview").length;
  await click(action("browse-cache"));
  await render(historyProps(fileB), "embedded-stale");
  await settle(pick, cacheShot);
  check(seen("chapter_preview").length === previews && !action("recognize"),
    "换文件后迟到的截图选择不能触发预览或启用识别");

  const options = { allowPickTargetMkv: true, resultTitle: { titleId: 0, sourceMpls: 101 } };
  await render(options, "source-choice");
  const choose = (value) => act(() => {
    const picker = action("timeline-source");
    picker.value = value;
    picker.dispatchEvent(new Event("change", { bubbles: true }));
  });
  const staleMpls = defer("chapter_scan");
  await click(action("manual-scan"));
  await choose("mkv");
  check(last("chapter_scan").source === defaults.mkvPath && last("chapter_scan").mplsId === null && rowName(5),
    "保留原盘时也可改读浏览选择的 MKV");
  await settle(staleMpls, scan(defaults.source, 101));
  check(rowName(5)?.value === "内嵌片尾", "切换来源后忽略迟到的原盘读取");
  await fill(rowName(0), "文件A的名称");
  await render({ ...options, source: "", sourceReason: "已退盘", sourceScope: "changed" }, "source-choice");
  check(rowName(0)?.value === "文件A的名称", "已在 MKV 上校对时退盘不影响其草稿");
  await render(options, "source-choice");
  await choose("mpls");
  check(!rowName(0) && targetSelect()?.value === "0", "切回原盘时不能借用 MKV 草稿");
  await render({ ...options, source: "", sourceReason: "已退盘" }, "no-disc");
  await fill(rowName(1), "无盘模式");
  await render(options, "no-disc");
  check(action("timeline-source")?.value === "mkv" && rowName(1)?.value === "无盘模式",
    "无盘时读取的 MKV 不因插入另一张盘而更换来源");
}

async function verifyEmbeddedSplit() {
  const path = "/rips/Series.mkv";
  const opts = { ...defaults, ...historyProps(path) };
  const show = async (props = opts) => act(() => root.render(<MkvSplitCard {...props} />));
  const names = () => [...surface.querySelectorAll(".mkv-split-title-input")];
  const files = () => [...surface.querySelectorAll(".mkv-split-output-name")].map((item) => item.textContent);
  const submit = () => surface.querySelector(".mkv-split-export");
  const exported = seen("chapter_mkv_split").length;
  const old = defer("chapter_scan");
  await show({ ...opts, ...historyProps("/rips/Old.mkv") });
  const current = defer("chapter_scan");
  await show();
  await settle(old, embeddedScan("/rips/Old.mkv"));
  check(!names().length && submit().disabled, "拆分不能借用旧文件时间轴");
  await settle(current, embeddedScan(path));
  check(!surface.querySelector(".mkv-split-title-select") && !surface.querySelector(".mkv-split-mode-row") &&
    textVisible("S02E03–E04") && names().length === 1 && submit().disabled, "内嵌模式隐藏播放列表和空片段，不自动分集");
  await click(action("guide-numbering"));
  check(files()[0].includes("S02E03") && names().length === 1, "采用集号不擅自设置切点");
  await click(action("guide-cuts"));
  check(files().length === 2 && files()[1].includes("S02E04") && textVisible("0:00:29") && !submit().disabled,
    "按实际章点而非计算的平均时长分集");
  await fill(names()[0], "手工标题");
  await show({ ...opts, guideMatch: { ...embeddedGuide, chapterNames: ["冲突"] } });
  check(!action("guide-cuts") && textVisible("盘表 1 章，时间轴 6 章") && names()[0].value === "手工标题",
    "盘表冲突不可改动既有拆分计划");
  await show();
  await click(surface.querySelector(".mkv-split-each"));
  await fill(names()[1], "保留此输入");
  await click(action("fill-guide-titles"));
  check(names().map((item) => item.value).join("|") === "|保留此输入|第三章|盘表中场||",
    "逐章套用盘表保留内嵌槽位、已有标题与空值");
  await click(action("use-reviewed-names"));
  check(names()[0].value === "内嵌片头" && names()[5].value === "内嵌片尾", "无需先打开命名卡也能逐章导入内嵌名");
  await click(action("guide-cuts"));
  check(names()[0].value === "手工标题" && files()[0].includes("S02E03"), "返回相同分集范围时找回原来的标题和集号");
  check(seen("chapter_mkv_split").length === exported, "采用切点或名称不能自动导出");
  const oldSplit = defer("chapter_mkv_split");
  await click(submit());
  await show({ ...opts, ...historyProps("/rips/Unrelated.mkv"), guideMatch: null });
  await settle(oldSplit, { warnings: [], outputs: [], message: "上一个文件的导出" });
  check(files().length === 1 && files()[0].includes("Unrelated - E01") && !textVisible("上一个文件的导出"),
    "文件变化后不得继承盘表集号、旧切点或旧导出结果");
}

async function run() {
  await verifyResultBindingAndReread();
  await verifyStaleScanAndCapture();
  await verifyStaleOcrAndApply();
  await verifyDirectPlaylistsAndPicker();
  await verifyEmbeddedMkvAndGuide();
  await verifyEmbeddedStaleReads();
  await verifyEmbeddedSplit();
  await verifyCorrection();
  await verifyAiRecognition();
  await verifySplitDiscoveryAndFileAccess();
  await verifyWebUiCache();
  document.querySelector("#result").textContent = "PASS";
}

run().catch((error) => { document.querySelector("#result").textContent = error.stack ?? String(error); });
