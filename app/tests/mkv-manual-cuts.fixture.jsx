// 离线 React 集成测试。所有扫描、任务、工具和能力响应均来自内存。
import { act } from "react";
import { createRoot } from "react-dom/client";
import { MkvSplitCard } from "../src/components/MkvSplitCard";
import { ToastProvider } from "../src/components/Toast";
import { chooseLanguage } from "../src/i18n/locale";
import { HostCapabilitiesProvider } from "../src/lib/hostCapabilities";
import "../src/App.css";
import "../src/FlatTheme.css";
import "../src/Controls.css";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const web = window.__BLUSHIFT_WEBUI__;
const surface = document.querySelector("main");
const root = createRoot(surface);
const check = (ok, message) => { if (!ok) throw new Error(message); };
const one = (selector) => surface.querySelector(selector);
const all = (selector) => [...surface.querySelectorAll(selector)];
const click = (element) => act(() => {
  check(element, "缺少操作控件");
  element.click();
});
const fill = (element, value) => act(() => {
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(element), "value").set.call(element, value);
  element.dispatchEvent(new Event(element.tagName === "SELECT" ? "change" : "input", { bubbles: true }));
});
const key = (element, key, options) => act(() => {
  element.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...options }));
});
const toggle = () => one(".mkv-manual-toggle");
const time = () => one(".mkv-manual-time");
const handles = () => all(".mkv-manual-handle");
const files = () => all(".mkv-split-output-name").map((n) => n.textContent);
const submit = () => one(".mkv-split-export");
const preroll = () => one(".mkv-split-truehd input");
const path = "/test/Live.mkv";
const total = 14400e9;
const official = [0, 3600123456789, 7200000000007, 10800e9];
const calls = [];
const requests = (command) => calls.filter((c) => c.command === command).map((c) => c.args);
const latest = () => requests("chapter_mkv_split").at(-1).request;
let trueHdFeature = web ? true : undefined;
let writable = true;
let nextScan, task, closed = 0;

function embedded(file, starts = official, tracks = [2]) {
  return {
    source: file, playlistPath: file, playlistId: null, timestampSource: "mkv", totalDurationNs: total,
    chapters: starts.map((startNs, index) => ({ startNs, index, durationNs: (starts[index + 1] ?? total) - startNs })),
    embeddedNames: starts.map((_, i) => "第" + (i + 1) + "首"), playitems: [], warnings: [], candidates: [],
    trueHdTrackIds: tracks, flacTrackIds: [], subtitleTrackIds: [],
  };
}
const snapshot = embedded(path);
const snapshotBefore = JSON.stringify(snapshot);
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
window.__TAURI_INTERNALS__ = {
  transformCallback: (fn) => fn,
  async invoke(command, args) {
    calls.push({ command, args });
    switch (command) {
      case "plugin:event|listen": return calls.length;
      case "plugin:event|unlisten": return;
      case "host_capabilities": return {
        host: web ? "webui" : "desktop_gui",
        features: { mkvSplit: writable, mkvSplitTrueHdPreroll: trueHdFeature },
        commands: { chapter_scan: { available: true }, chapter_mkv_split: { available: writable } },
      };
      case "chapter_tool_status": return { available: true, mkvmergeAvailable: true };
      case "webui_media_handoff": {
        const ticket = "clip-" + requests(command).length;
        return {
          ticket, fileName: args.path.split("/").at(-1), smbPath: null, isAudio: false, subtitles: [],
          streamUrl: "/stream/" + ticket, playlistUrl: "/list/" + ticket + ".m3u",
        };
      }
      case "chapter_scan": {
        const response = nextScan;
        nextScan = undefined;
        return response ?? (args.source === path ? snapshot : embedded(args.source, [], []));
      }
      case "chapter_mkv_split":
        task = Promise.withResolvers();
        return task.promise;
      default: throw new Error("未模拟的 IPC " + command);
    }
  },
};

const show = (file = path, props = {}, session = "default") => act(() => root.render(
  <HostCapabilitiesProvider key={session}><ToastProvider>
    <MkvSplitCard mkvPath={file} mkvFileName={file.split("/").at(-1)} source="" sourceReason="已退盘"
      titles={null} busy={false} selected={new Set()} onClose={() => { closed++; }} {...props} />
  </ToastProvider></HostCapabilitiesProvider>,
));
const finish = (overrides = {}) => act(() => {
  const request = latest();
  task.resolve({
    ...request, jobId: "test", warnings: [], message: "", elapsedMs: 100, toolPath: "mkvmerge", partsSpec: "",
    ...(request.trueHdPreroll && { vlcPlaylistPath: "/test/Blushift - VLC.m3u8" }),
    outputs: request.segments.map(({ fileName, ranges }, index) => ({
      index, fileName, path: "/test/" + fileName, ...ranges[0], sizeBytes: 500, durationNs: 20e9,
      trueHdLeadNs: request.trueHdPreroll && index === 1 ? 9_000_000 : 0,
      ...(request.trueHdPreroll && index === 1 && { vlcStartNs: 8_500_000 }),
    })),
    ...overrides,
  });
});

async function verifyChapters() {
  await show();
  const initial = requests("chapter_scan");
  check(initial.length === 1 && initial[0].forSplit === true && initial[0].source === path &&
    initial[0].mplsId === null, "无盘时只为当前目标 MKV 请求可无章的时间轴");
  check(!time() && toggle().getAttribute("aria-pressed") === "false" && submit().disabled &&
    preroll().checked, "默认信任章点，并保留 TrueHD 起音");
  await click(one(".mkv-split-each"));
  await fill(one(".mkv-split-title-input"), "序曲");
  await click(all(".mkv-split-name-toggle")[1]);
  await fill(one(".mkv-split-name-input"), "Encore.mkv");
  const before = files().join("|");
  await click(toggle());
  check(time().value === "01:00:00.123456789" && handles().length === 3 &&
    files().join("|") === before && !one(".mkv-split-chapter-controls"), "继承已选章点、编号、标题与全名");
  check(!one('[data-chapter-action="use-reviewed-names"]'), "调整后的时间轴不能误用校对稿定位");
  const first = handles()[0];
  check(first.getAttribute("role") === "slider" && first.tabIndex === 0 && first.getAttribute("aria-valuetext") === time().value &&
    first.getAttribute("aria-label") && document.getElementById(first.getAttribute("aria-describedby")),
    "键盘标记提供读屏名称、精确值与操作提示");
  check(document.getElementById(preroll().getAttribute("aria-describedby")).textContent.includes("Atmos"),
    "TrueHD 提示与复选框关联");
  for (const bad of ["00:61:00", "00:00:01.1234567890", "0", "14400", "7200.000000007", "7201"]) {
    await fill(time(), bad);
    await key(time(), "Enter");
    check(submit().disabled && time().getAttribute("aria-invalid") === "true" &&
      document.getElementById(time().getAttribute("aria-describedby")).getAttribute("role") === "alert" &&
      first.getAttribute("aria-valuetext") === "01:00:00.123456789", "错误输入不得替换有效范围 " + bad);
  }
  await key(time(), "Escape");
  check(!closed && !submit().disabled && time().value === "01:00:00.123456789", "Esc 放弃输入而不关闭整个工具");
  await fill(time(), "3599.000000009");
  check(submit().disabled && !one(".mkv-manual-apply").disabled, "尚未应用不能提交旧计划");
  await key(time(), "Enter");
  check(time().value === "00:59:59.000000009" && files().join("|") === before, "精调后保留全名和标题");
  await fill(one('[aria-label="微调步长"]'), "1");
  await act(() => first.focus());
  await key(first, "ArrowRight");
  check(time().value === "00:59:59.001000009" && document.activeElement === first, "方向键微调毫秒保留焦点和余下纳秒");
  // 合成 PointerEvent 不会向浏览器注册真实设备，单独记录捕获请求。
  let captured;
  first.setPointerCapture = (pointerId) => { captured = pointerId; };
  const pointer = (type, x, shiftKey = true) => act(() => {
    first.dispatchEvent(new PointerEvent(type, { pointerId: 8, isPrimary: true, clientX: x, shiftKey, bubbles: true }));
  });
  await pointer("pointerdown", 150);
  await pointer("pointermove", 157);
  check(captured === 8 && submit().disabled && time().value === "00:59:59.008000009",
    "四小时演出 Shift 拖动按所选步长预览，阻止并发导出");
  await pointer("pointercancel", 157);
  check(!submit().disabled && time().value === "00:59:59.001000009", "取消拖动保留原值");
  await pointer("pointerdown", 150);
  await pointer("pointerup", 156);
  check(time().value === "00:59:59.007000009", "提交一次精细拖动");
  await pointer("pointerdown", 150, false);
  await pointer("pointerup", 280, false);
  check(time().value !== "00:59:59.007000009" && files().join("|") === before, "普通拖动按时间轴跨度换算");
  await key(first, "z", { ctrlKey: true });
  check(time().value === "00:59:59.007000009", "整次拖动可以一次撤销");
  await click(one(".mkv-manual-new"));
  await fill(time(), "00:10:00.012345678");
  await click(one(".mkv-manual-apply"));
  check(handles().length === 4 && time().value === "00:10:00.012345678" && files()[2] === "Encore.mkv",
    "在前方新增切点后全名不能转移到别的段");
  await key(handles()[0], "Delete");
  check(files().join("|") === before && document.activeElement === first, "删除切点后焦点移动到相邻标记");
  await click(one(".mkv-manual-clear"));
  check(!handles().length && submit().disabled && time().value === "", "可从空白开始，不能导出整片");
  await click(one(".mkv-manual-undo"));
  check(handles().length === 3 && files().join("|") === before, "撤销清空后找回文件名");
  await click(one(".mkv-manual-restore"));
  check(time().value === "01:00:00.123456789" && files().join("|") === before, "恢复最初章点和各行文件名");
  await fill(time(), "01:00:12.345678901");
  await key(time(), "Enter");
  await click(toggle());
  check(!time() && files().join("|") === before && one(".mkv-split-each").getAttribute("aria-pressed") === "true",
    "退出手动模式后原方案仍可用");
  await click(toggle());
  await click(one(".mkv-split-scan"));
  check(time().value === "01:00:12.345678901" && files().join("|") === before, "相同时间轴重读与切换模式保留微调");
  await click(one(".mkv-manual-new"));
  await fill(time(), "13000");
  await key(time(), "Enter");
  await click(all(".mkv-split-name-toggle").at(-1));
  await fill(all(".mkv-split-name-input").at(-1), "Finale.mkv");
  await click(toggle());
  await click(one('[aria-label="均分 2 集"]'));
  await click(toggle());
  check(handles().length === 1 && time().value === "02:00:00.000000007", "新方案只继承其自身的切点");
  await click(toggle());
  await click(one(".mkv-split-each"));
  await click(toggle());
  check(handles().length === 4 && files().at(-1) === "Finale.mkv" && time().value === "01:00:12.345678901",
    "返回原预设后找回手动切点和新增段文件名");
  await key(handles().at(-1), "Delete");
  await act(() => handles()[0].focus());
  const scans = requests("chapter_scan").length;
  for (const [language, label, warning] of [["en", "Manual cuts", "keyframes"], ["ja", "手動分割", "キーフレーム"],
    ["zh-CN", "手动切点", "关键帧"]]) {
    chooseLanguage(language);
    await show();
    check(toggle().textContent === label && one(".mkv-split-table-head").textContent.includes(warning) &&
      requests("chapter_scan").length === scans && files().join("|") === before && time().value === "01:00:12.345678901",
      "切换界面语言保留时间与文件名 " + language);
    for (const theme of ["light", "dark"]) {
      document.documentElement.dataset.theme = theme;
      surface.style.width = "360px";
      const editor = one(".mkv-manual");
      check(editor.scrollWidth <= editor.clientWidth + 1 && one(".mkv-manual-rail").clientWidth > 300 &&
        handles()[0].getBoundingClientRect().width >= 24, "窄屏和两种主题保持编辑器可操作 " + language + theme);
    }
  }
  surface.style.width = "";
  await show(path, { busy: true });
  check(time().disabled && preroll().disabled && submit().disabled &&
    handles().every((e) => e.getAttribute("aria-disabled") === "true" && e.tabIndex < 0),
    "任务忙时禁止修改或提交");
  await show();
  check(preroll().checked, "手动调整、修改命名和切换语言不关闭起音");
  await click(preroll());
  check(one(".mkv-split-truehd").textContent.includes("不重复音频包") &&
    !one(".mkv-split-truehd").textContent.includes("VLC"), "关闭后提示按原轨拆分，不再要求使用播放列表");
  await click(submit());
  const request = latest();
  check(request.trueHdPreroll === false && request.segments.length === 4 &&
    request.segments[0].ranges[0].endNs === 3612345678901 && request.segments[1].ranges[0].startNs === 3612345678901 &&
    request.segments[1].fileName === "Encore.mkv" && request.segments[3].ranges[0].endNs === null,
    "手动切点经原 segments 请求提交，明确发送关闭选项");
  await click(submit());
  check(requests("chapter_mkv_split").length === 1 && time().disabled && preroll().disabled, "导出中锁定编辑器并拒绝重复请求");
  await act(() => task.reject("[MKV_SPLIT_TIMELINE_FAILED] mock"));
  check(one(".mkv-split-error") && files().join("|") === before && !time().disabled, "失败后能原样重试");
  await click(preroll());
  await click(submit());
  check(latest().trueHdPreroll === true && JSON.stringify(latest().segments) === JSON.stringify(request.segments),
    "起音不改变视频范围");
  await finish();
  check(all(".mkv-split-result-meta").filter((node) => node.textContent.includes("TrueHD")).length === 1 &&
    one(".mkv-split-result-list").textContent.includes("9 ms"), "仅展示各文件实际预读时长");
  check(one(".mkv-split-vlc")?.textContent.includes("/test/Blushift - VLC.m3u8") &&
    !one(".mkv-split-result-list").textContent.includes(".m3u8") &&
    (!web || one(".mkv-split-vlc").textContent.includes(".m3u")), "列表独立展示，不当作剧集");
  if (web) {
    const play = all(".mkv-split-result-list .external-play-actions")[1].querySelector("button");
    const originalClick = HTMLAnchorElement.prototype.click;
    const originalNow = Date.now;
    const downloads = [];
    let now = originalNow();
    try {
      HTMLAnchorElement.prototype.click = function () { downloads.push([this.pathname, this.download]); };
      Date.now = () => now;
      await click(play);
      await click(play);
      now += 15 * 60 * 1000;
      await click(play);
      check(requests("webui_media_handoff").length === 2 &&
        requests("webui_media_handoff").every(({ path }) => path === "/test/Encore.mkv") &&
        downloads.every(([, name]) => name === "Encore.m3u") &&
        downloads.map(([url]) => url).join() === "/list/clip-1.m3u,/list/clip-1.m3u,/list/clip-2.m3u",
        "WebUI 同一首歌在票据过期后重新获取 VLC 播放列表");
    } finally {
      Date.now = originalNow;
      HTMLAnchorElement.prototype.click = originalClick;
    }
  }
  check(JSON.stringify(snapshot) === snapshotBefore, "手动操作没有修改扫描对象");
  await click(preroll());
  await click(preroll());
  await click(submit());
  await finish({ vlcPlaylistPath: undefined, warnings: ["[MKV_SPLIT_VLC_PLAYLIST] test"] });
  check(!one(".mkv-split-vlc") && all(".mkv-split-result-list li").length === 4 &&
    all(".mkv-split-result [role=status]").some((el) =>
      el.textContent.includes("mpv") && el.textContent.includes(".m3u") === web),
    "播放列表写入失败后保留已发布的 MKV 和可用的播放方式");
}

async function verifyBlankAndStale() {
  const pending = Promise.withResolvers();
  nextScan = pending.promise;
  await show("/test/Old.mkv");
  const file = "/test/Blank.mkv";
  const blank = embedded(file, [], [1]);
  delete blank.embeddedNames;
  nextScan = blank;
  await show(file);
  await act(() => pending.resolve(embedded("/test/Old.mkv")));
  check(!handles().length && !toggle() && time().value === "" && preroll().checked &&
    files().join() === "Blank - E01.mkv" && submit().disabled, "换源丢弃旧响应，空章 MKV 直接提供空白编辑器");
  const rail = one(".mkv-manual-rail");
  const box = rail.getBoundingClientRect();
  await act(() => {
    rail.dispatchEvent(new PointerEvent("pointermove", { bubbles: true, pointerType: "mouse", clientX: box.left + box.width / 2 }));
  });
  check(one(".mkv-manual-preview")?.textContent === "02:00:00.000" && submit().disabled,
    "长时间轴悬停预览不改变计划");
  await act(() => {
    rail.dispatchEvent(new MouseEvent("click", { bubbles: true, clientX: box.left + box.width / 2 }));
  });
  check(time().value === "02:00:00.000" && !submit().disabled, "直接点击时间轴添加切点");
  await click(preroll());
  const retry = Promise.withResolvers();
  nextScan = retry.promise;
  await click(one(".mkv-split-scan"));
  check(submit().disabled && time().disabled, "重读期间不提交旧结果");
  await act(() => retry.reject("[CHAPTERS_EMPTY] legacy"));
  check(one(".mkv-split-error") && submit().disabled && time().disabled, "旧服务器拒绝空章时保留错误并停止提交");
  nextScan = blank;
  await click(one(".mkv-split-scan"));
  check(!one(".mkv-split-error") && !submit().disabled && time().value === "02:00:00.000" &&
    !preroll().checked, "重读成功保留相同时间轴草稿和起音选择");
  await fill(time(), "1800.1");
  nextScan = { ...blank, totalDurationNs: 3600e9 };
  await click(one(".mkv-split-scan"));
  check(!handles().length && !one(".mkv-manual-undo") && time().value === "" && submit().disabled,
    "同名文件时长发生变化，不能恢复旧时间轴、输入或撤销记录");
  await fill(time(), "1800.1");
  await key(time(), "Enter");
  check(!submit().disabled, "新的无章时间轴可以重新设置切点");
  await click(submit());
  check(latest().trueHdPreroll === false, "同一文件的时间轴变化也尊重关闭选择");
  await show("/test/Other.mkv");
  await finish();
  check(!one(".mkv-split-result") && time().value === "" && !preroll() && submit().disabled, "迟到的导出不能污染新文件");
  nextScan = { ...embedded("/test/Invalid.mkv", []), totalDurationNs: 0 };
  await show("/test/Invalid.mkv");
  check(!time() && one(".mkv-split-error") && submit().disabled, "无章且无有效时长时不能手动导出");
  nextScan = embedded("/test/Mismatch.mkv", []);
  await show("/test/Unexpected.mkv");
  check(!time() && one(".mkv-split-error") && submit().disabled, "来源不匹配时不建立空白时间轴");
}

async function verifyPlaylistAndCapabilities() {
  const source = "/disc";
  nextScan = {
    source, playlistId: "00100", playlistPath: source + "/00100.mpls", timestampSource: "mpls",
    totalDurationNs: 605e9, candidates: [], warnings: [], chapters: [],
    playitems: [[0, 5], [5, 200], [205, 200], [405, 200]].map(([start, duration], i) =>
      ({ clipId: String(i), startNs: start * 1e9, durationNs: duration * 1e9 })),
  };
  await show(path, { source, sourceReason: null }, "disc");
  check(!("forSplit" in requests("chapter_scan").at(-1)) && preroll().checked && !time(),
    "MPLS 扫描不发送 forSplit，默认由后端按目标 MKV 检测 TrueHD");
  await click(one(".mkv-split-merge"));
  await click(toggle());
  check(handles().length === 3 && files().length === 2 && !one(".mkv-split-cell-check input").checked,
    "手动模式保留 PlayItem 合并和短片段跳过状态");
  await click(submit());
  const segments = latest().segments;
  check(latest().trueHdPreroll === true, "MPLS 分割默认开启起音");
  check(segments[0].ranges[0].startNs === 5e9 && segments[0].ranges[0].endNs === 405e9 &&
    segments[1].ranges[0].endNs === null, "导出仍跳过片头、合并相邻片段");
  await finish();
  trueHdFeature = web ? undefined : false;
  await show(path, {}, "unsupported");
  check(!preroll(), "不支持的主机或未声明能力的 WebUI 不显示起音");
  trueHdFeature = true;
  nextScan = { ...snapshot, trueHdTrackIds: undefined };
  await show(path, {}, "unknown");
  check(!preroll(), "轨道表确认不含 TrueHD 时不展示开关");
  await click(one(".mkv-split-each"));
  await click(submit());
  check(latest().trueHdPreroll === false, "没有 TrueHD 轨道时不要求预读");
  await finish();
  nextScan = { ...snapshot, flacTrackIds: undefined, subtitleTrackIds: undefined, trueHdTrackIds: undefined };
  await show(path, {}, "large-track-table");
  check(preroll()?.checked && one(".mkv-split-truehd").textContent.includes("仅在目标 MKV"),
    "轨道表超出预览上限时仍默认按需保留起音");
  writable = false;
  await show(path, {}, "dry");
  await click(toggle());
  await fill(time(), "33.2");
  await key(time(), "Enter");
  const count = requests("chapter_mkv_split").length;
  await click(submit());
  check(files().length === 2 && submit().disabled && !preroll() && requests("chapter_mkv_split").length === count,
    "只读模式可预览手动计划但不能导出或启用起音");
}

async function run() {
  await verifyChapters();
  await verifyBlankAndStale();
  await verifyPlaylistAndCapabilities();
  check(!calls.some(({ command }) => /chapter_(apply|ocr)|dialog_|deps_install/.test(command)), "只调用拆分所需接口");
  document.querySelector("#result").textContent = "PASS";
}
run().catch((error) => { document.querySelector("#result").textContent = error.stack ?? String(error); });
