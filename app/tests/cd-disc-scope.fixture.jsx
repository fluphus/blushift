import { act, StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { CdPanel } from "../src/components/CdPanel";
import { DiscEventsProvider } from "../src/components/DiscEventsProvider";
import { PlayerEventsProvider } from "../src/components/PlayerEventsProvider";
import { ToastProvider, ToastStack } from "../src/components/Toast";
import { HostCapabilitiesProvider } from "../src/lib/hostCapabilities";
import { clearCdProbeCache } from "../src/lib/pageProbeCache";
import { setSelectedDrive } from "../src/lib/selectedDrive";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const surface = document.querySelector("main");
let renderError;
const root = createRoot(surface, { onUncaughtError(error) { renderError = error; } });
const calls = [];
const replies = new Map();
const listeners = new Map();
const callbacks = [];
let lookupBeforeRip = false;
let probeDiagnostics = [];
let nextJob = 0;

function check(condition, message) {
  if (renderError) throw renderError;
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

function probeData(drive) {
  const lengthFrames = drive === "A" ? 9000 : 12000;
  return {
    drive,
    toc: {
      leadoutLba: lengthFrames, audioTrackCount: 1, dataTrackCount: 0, totalFrames: lengthFrames,
      tracks: [{ number: 1, kind: "audio", startLba: 0, pregapFrames: 0, lengthFrames }],
    },
    identity: null,
    offset: { available: false },
    calibration: { effective: null },
    htoaCandidateFrames: null,
    multiSession: false,
    cdText: null,
    discIds: { cddbId: null, mbDiscid: null, arId1: null, arId2: null },
    diagnostics: probeDiagnostics,
  };
}

function metadata(title) {
  const candidate = {
    source: "spotify", id: title, sourceUrl: null, kind: "track",
    title, artist: null, date: null, barcode: null, releaseStatus: null,
    country: null, trackCount: 1, format: null, label: null, score: 1, scoreReasons: [],
  };
  return {
    candidates: [candidate], sources: [], warnings: [], cover: null,
    musicbrainz: { status: "skipped", discid: null },
    selected: { candidate, warnings: [], tracks: [{ number: 1, title, durationMs: null, artist: null }] },
  };
}

const lyrics = {
  enabled: true,
  warnings: [],
  tracks: [{
    number: 1, status: "found", statusLabel: "已匹配", message: null,
    candidates: [{
      source: "lrclib", lrclibId: 1, trackName: "A-lyrics", artistName: null, durationSecs: null,
      hasPlain: true, plainLyrics: "A-lyrics", syncedLyrics: null, reasons: [],
    }],
  }],
};

window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
  unregisterListener(event, id) { listeners.get(event)?.delete(id); },
};
window.__TAURI_INTERNALS__ = {
  transformCallback(callback) { return callbacks.push(callback) - 1; },
  async invoke(command, args) {
    calls.push({ command, args });
    const queued = replies.get(command)?.shift();
    if (queued) return queued;
    switch (command) {
      case "plugin:event|listen": {
        const handlers = listeners.get(args.event) ?? new Set();
        handlers.add(args.handler);
        listeners.set(args.event, handlers);
        return args.handler;
      }
      case "plugin:event|unlisten": return undefined;
      case "host_capabilities": return {
        host: "desktop_gui",
        commands: {
          cd_lookup_metadata: { available: true },
          cd_metadata_settings_get: { available: true },
        },
      };
      case "disc_lease_snapshot": return [];
      case "cd_list_drives": return ["A", "B"].map((drive) => ({ drive, label: null }));
      case "cd_tool_status": return { ready: true, missing: [], offsets: { note: "" } };
      case "cd_probe_toc": return probeData(args.letter);
      case "cd_metadata_settings_get": return {
        autoLookupMetadata: false, autoLookupBeforeRip: lookupBeforeRip,
        autoLookupBeforeRipTimeoutMs: 15000, experimentalPlatformSources: true,
        itunesStorefront: "us", sourcePriority: [], warning: null,
      };
      case "cd_lyrics_settings_get": return {
        enabled: true, mode: "plain", embedPlain: true, writeLrc: true,
        embedUnsyncedCompat: false, embedSyncedTag: false, warning: null,
      };
      case "cd_lyrics_lookup": return lyrics;
      case "player_status": return { running: false };
      case "makemkv_rip_status":
      case "cd_job_status": return { active: [], last: [] };
      case "cd_rip_start": return {
        drive: args.request.drive, jobId: "job-" + ++nextJob, startedAt: new Date().toISOString(),
      };
      default: throw new Error("缺少模拟 IPC：" + command);
    }
  },
};

async function render(pinned) {
  await act(() => root.render(null));
  calls.length = 0;
  clearCdProbeCache();
  lookupBeforeRip = pinned;
  probeDiagnostics = [];
  localStorage.setItem("blushift.cd.outputDir", "C:\\Music\\CD");
  localStorage.setItem("blushift.ctdbRepairAcknowledged", "1");
  setSelectedDrive("A");
  await act(() => root.render(
    <StrictMode>
      <HostCapabilitiesProvider>
        <ToastProvider>
          <PlayerEventsProvider>
            <DiscEventsProvider>
              {pinned ? (
                <>
                  <article id="drive-a"><CdPanel fixedDrive="A" /></article>
                  <article id="drive-b"><CdPanel fixedDrive="B" /></article>
                </>
              ) : <CdPanel />}
            </DiscEventsProvider>
          </PlayerEventsProvider>
          <ToastStack />
        </ToastProvider>
      </HostCapabilitiesProvider>
    </StrictMode>,
  ));
}

function button(scope, label) {
  const match = [...scope.querySelectorAll("button")].find((item) => item.textContent.trim() === label);
  check(match, "找不到按钮：" + label);
  return match;
}

async function click(scope, label) {
  const target = button(scope, label);
  check(!target.disabled, "按钮不可用：" + label + " " + target.title);
  await act(() => target.click());
}

async function edit(scope, selector, value) {
  const input = scope.querySelector(selector);
  check(input, "找不到字段：" + selector);
  const prototype = input.tagName === "SELECT" ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
  await act(() => {
    Object.getOwnPropertyDescriptor(prototype, "value").set.call(input, value);
    input.dispatchEvent(new Event(input.tagName === "SELECT" ? "change" : "input", { bubbles: true }));
  });
}

async function lookupPlatform(scope, suffix) {
  await edit(scope, '[aria-label="平台 URL"]', "https://open.spotify.com/track/" + suffix);
  check(!scope.querySelector('.cd-platform-url input[type="checkbox"]'), "已启用的来源无需再次勾选");
  const queries = () => calls.filter(({ command }) => command === "cd_lookup_metadata_platform_url");
  const before = queries().length;
  await click(scope, "联网查询");
  check(queries().length === before + 1 && queries().at(-1).args.confirmRisk, "仅发送用户主动发起的查询");
}

async function importTrack() {
  await edit(surface, '.cd-lyrics-import select', "1");
  await edit(surface, '.cd-lyrics-import input', "C:\\Music\\lyrics.txt");
  await click(surface, "导入");
}

const ripRequests = () => calls.filter(({ command }) => command === "cd_rip_start").map(({ args }) => args.request);
const hasLyrics = () => surface.textContent.includes("本次抓轨将写入所选歌词");

function change(kind, drive, label) {
  return act(() => {
    const payload = { kind, drive, label, at: new Date().toISOString() };
    for (const id of listeners.get("disc://event")) callbacks[id]({ payload });
  });
}

async function sameDiscReturn() {
  await render(true);
  const a = document.querySelector("#drive-a");
  check(!calls.some(({ command }) => command === "cd_probe_toc"), "切换入口不应读取光盘");
  check(a.querySelector(".bs-command-deck").hidden && a.querySelector(".bs-fit-split").hidden, "初始页面应收起工具和曲目表");
  await click(a, "更多设置");
  check(!a.querySelector(".bs-command-deck").hidden, "设置未展开");
  await click(a, "返回");
  check(a.querySelector(".bs-command-deck").hidden, "返回后未收起设置");
  await click(a, "保存音乐…");
  check(ripRequests().length === 0, "保存音乐入口只应读取曲目");
  check(!a.querySelector(".bs-fit-split").hidden && a.querySelector(".bs-track-inline-input"), "读取后应显示曲目");
  await edit(a, ".bs-track-inline-input", "手工填写的曲名");
  await click(a, "返回");
  check(a.querySelector(".bs-fit-split").hidden, "返回后应收起曲目表");
  await click(a, "查看曲目");
  check(!a.querySelector(".bs-fit-split").hidden && a.querySelector(".bs-track-inline-input").value === "手工填写的曲名",
    "回到同一张 CD 应保留曲名");
  check(calls.filter(({ command }) => command === "cd_probe_toc").length === 1, "返回曲目表不应重新读盘");
  await change("ejected", "A");
  await change("inserted", "A", "another-disc");
  check(a.querySelector(".bs-command-deck").hidden && !a.querySelector(".bs-track-inline-input"), "换盘后仍显示旧曲目");
  await click(a, "保存音乐…");
  check(a.querySelector(".bs-track-inline-input").value === "", "换盘后保留了另一张盘的曲名");
}

async function fixedDriveRace() {
  await render(true);
  const a = document.querySelector("#drive-a");
  const b = document.querySelector("#drive-b");
  await click(a, "保存音乐…");
  const oldPlatform = defer("cd_lookup_metadata_platform_url");
  await lookupPlatform(a, "old");
  const oldLookup = defer("cd_lookup_metadata");
  await click(a, "保存音乐");
  check(calls.some(({ command }) => command === "cd_lookup_metadata"), "A 未进入抓轨前查询");
  await act(() => setSelectedDrive("B"));
  await click(b, "保存音乐…");
  const newPlatform = defer("cd_lookup_metadata_platform_url");
  await lookupPlatform(b, "new");
  await act(() => {
    oldPlatform.resolve(metadata("A-stale-platform"));
    oldLookup.resolve(metadata("A-stale-metadata"));
  });
  check(!surface.textContent.includes("A-stale-"), "切走后应用了 A 的迟到结果");
  check(button(b, "查询中…").disabled, "A 的完成修改了 B 的忙碌状态");
  check(ripRequests().length === 0, "A 的延迟查询启动了抓轨");
  await act(() => newPlatform.resolve(metadata("B-current")));
  await click(b, "应用专辑信息");
  await click(b, "保存音乐");
  const [request] = ripRequests();
  check(request?.drive === "B" && request.metadata?.album === "B-current", "B 未按本盘元数据启动");
}

async function changingDiscRace() {
  await render(false);
  await click(surface, "读取曲目");
  await click(surface, "获取歌词");
  await click(surface, "全选最佳候选");
  check(hasLyrics(), "A 的歌词未写入待抓轨载荷");
  const oldImport = defer("cd_lyrics_import");
  await importTrack();
  await act(() => setSelectedDrive("B"));
  await click(surface, "读取曲目");
  check(!hasLyrics() && !surface.textContent.includes("A-lyrics"), "相同轨数的 B 残留 A 的歌词");
  const newImport = defer("cd_lyrics_import");
  await importTrack();
  await act(() => oldImport.reject("A-stale-import"));
  check(button(surface, "导入中…").disabled, "A 的导入返回解除了 B 的忙碌状态");
  check(!surface.textContent.includes("A-stale-import"), "B 显示了 A 的导入错误");
  await act(() => newImport.resolve({ path: "B-current.txt", format: "txt", plainLyrics: "B", syncedLyrics: null }));
  check(hasLyrics(), "B 的导入未写入待抓轨载荷");
  const oldLyrics = defer("cd_lyrics_lookup");
  await click(surface, "获取歌词");
  await click(surface, "重新读取曲目");
  await act(() => oldLyrics.resolve(lyrics));
  check(!hasLyrics() && !surface.textContent.includes("A-lyrics"), "重探后残留歌词或回填旧查询");

  const staleProbe = defer("cd_probe_toc");
  await click(surface, "重新读取曲目");
  await change("ejected", "B");
  await act(() => staleProbe.resolve(probeData("B")));
  check(button(surface, "保存音乐").disabled, "B 已弹出却回填了迟到 TOC");

  await click(surface, "读取曲目");
  await click(surface, "保存音乐");
  check(ripRequests()[0]?.lyrics === null, "B 的抓轨请求携带了重探前的歌词");
  const oldCancel = defer("cd_rip_cancel");
  await click(surface, "取消保存");
  const target = calls.find(({ command }) => command === "cd_rip_cancel")?.args;
  check(target?.drive === "B" && target.jobId, "取消请求未绑定 B 的任务");
  await act(() => setSelectedDrive("A"));
  await click(surface, "读取曲目");
  await click(surface, "保存音乐");
  await act(() => oldCancel.reject("B-stale-cancel"));
  check(ripRequests().length === 2 && ripRequests()[1].drive === "A", "A 抓轨未独立启动");
  check(!surface.textContent.includes("B-stale-cancel"), "B 的取消错误回填到 A");
  check(!button(surface, "取消保存").disabled, "B 的取消回调影响了 A 的任务");
  await act(() => setSelectedDrive("B"));
  check(!button(surface, "取消保存").disabled, "B 的原取消锁未释放");
}

async function mixedDiscCyanripGuard() {
  await render(false);
  const message =
    "stock cyanrip 0.9.3.1 无法按当前 TOC 整盘抓取末音频轨 1：缺少尾随数据轨的音频区 lead-out 证据";
  probeDiagnostics = [{ stage: "cyanrip", message }];
  await click(surface, "读取曲目");

  const alert = [...surface.querySelectorAll('[role="alert"]')]
    .find((node) => node.textContent.includes(message));
  check(alert !== undefined, "整盘不可抓取提示未直接展示");
  check(alert.closest("details") === null, "整盘不可抓取提示仍被折叠");
  check(
    ![...surface.querySelectorAll("details")].some((node) => node.textContent.includes(message)),
    "整盘不可抓取提示仍混入非致命诊断折叠区",
  );

  const start = button(surface, "保存音乐");
  check(start.disabled, "混合盘开始抓轨按钮未禁用");
  check(start.title.includes("cyanrip") && start.title.includes("已阻止抓轨"), "按钮未说明整盘不可抓取的原因：" + start.title);
  check(ripRequests().length === 0, "混合盘仍提交了抓轨请求");
  check(!button(surface, "重新读取曲目").disabled, "混合盘探测被禁用");
  check(!button(surface, "自动匹配专辑").disabled, "混合盘元数据查询被禁用");

  probeDiagnostics = [];
  await click(surface, "重新读取曲目");
  check(!button(surface, "保存音乐").disabled, "重新探测无边界诊断后开始按钮仍禁用");
  check(!surface.textContent.includes(message), "重新探测后仍残留整盘不可抓取提示");
}

async function discChangeNotifications() {
  await render(false);
  const pending = defer("makemkv_rip_status");
  await change("ejected", "A");
  await change("inserted", "B", "disc-b");
  await change("inserted", "A", "disc-a1");
  await change("inserted", "A", "disc-a2");
  await change("updated", "A", "disc-a2");
  await act(() => pending.resolve({ active: [] }));
  const notices = surface.querySelector(".toast-stack");
  check(notices.querySelectorAll(".toast.success").length === 2, "每台光驱应只显示一次最新插盘通知");
  check(notices.textContent.includes("disc-b") && notices.textContent.includes("disc-a2"), "切换光盘丢失了其它盘的提示");
  check(!/disc-a1|内已无光盘/.test(notices.textContent), "仍在显示旧盘或迟到的弹盘提示");

  const status = defer("makemkv_rip_status");
  const cancel = defer("makemkv_rip_cancel");
  await change("ejected", "A");
  await act(() => status.resolve({ active: [{ drive: "A", jobId: "old-job" }] }));
  await change("inserted", "A", "disc-a3");
  await act(() => cancel.resolve());
  check(notices.querySelector(".toast.warn")?.textContent.includes("已取消"), "新盘提示覆盖了任务取消警告");
  check(notices.textContent.includes("disc-a3"), "任务取消警告覆盖了当前盘提示");
}

async function run() {
  try {
    await sameDiscReturn();
    await fixedDriveRace();
    await changingDiscRace();
    await mixedDiscCyanripGuard();
    await discChangeNotifications();
    const unused = [...replies.entries()].filter(([, queue]) => queue.length > 0);
    check(unused.length === 0, "存在未使用的模拟 IPC：" + unused.map(([command]) => command));
    document.querySelector("#result").textContent = "PASS";
  } catch (error) {
    document.querySelector("#result").textContent = error.stack ?? String(error);
  } finally {
    await act(() => root.unmount());
  }
}

void run();
