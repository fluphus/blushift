import { act, StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "../src/App";
import { setSelectedDrive } from "../src/lib/selectedDrive";
import { cdOffsetNotice } from "../src/lib/cdCalibration";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const main = document.querySelector("main");
const root = createRoot(main);
const one = (selector) => main.querySelector(selector);
const all = (selector) => [...main.querySelectorAll(selector)];
const visible = (button) => button.getClientRects().length && !button.closest('[inert],[hidden]');
const button = (text) => all("button").find((b) => visible(b) && b.textContent.trim() === text);
function check(value, message) {
  if (!value) throw Error(message + "\n" + main.innerText.slice(0, 550));
}
async function click(element) {
  const node = typeof element === "string" ? button(element) : element;
  check(node && !node.disabled && visible(node), "控件不可用 " + (node?.textContent || element));
  await act(() => node.click());
}
async function fill(selector, value) {
  const el = one(selector);
  await act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

const calls = [];
const queries = (cmd) => calls.filter(([name]) => name === cmd).map(([, args]) => args);
const listeners = new Map();
const callbacks = new Map();
let nextId = 0;
const device = (drive, product, mediaPresent = true) => ({
  drive, identity: { vendor: "LG", product, revision: "1.00" }, ready: false, mediaPresent, label: null,
});
const inventory = [device("F", "BD-1"), device("G", "BD-2", false)];
let pendingScan;
let active = null;
let effective = {
  source: "default_zero", offset: 0, adopted: false, verified: false,
  sourceLabel: "未验证", needsConfirmation: false, summary: "未找到精确匹配",
};
const calibration = () => ({
  effective, record: null, records: [], storePath: "test", warning: null, recoveredFromBackup: false,
});
const toc = {
  audioTrackCount: 14, dataTrackCount: 0, leadoutLba: 168000, totalFrames: 168000,
  tracks: Array.from({ length: 14 }, (_, i) => ({
    number: i + 1, kind: "audio", startLba: i * 12000, pregapFrames: 0, lengthFrames: 12000,
  })),
};

window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener(_event, id) { listeners.delete(id); } };
window.__TAURI_INTERNALS__ = {
  metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
  transformCallback(callback) { callbacks.set(++nextId, callback); return nextId; },
  unregisterCallback(id) { callbacks.delete(id); },
  async invoke(cmd, args) {
    calls.push([cmd, args]);
    switch (cmd) {
      case "plugin:event|listen": listeners.set(++nextId, args); return nextId;
      case "plugin:event|unlisten": listeners.delete(args.eventId); return;
      case "plugin:window|is_maximized": return false;
      case "app_info": return { version: "test", platform: "Windows" };
      case "disc_list_drives": return pendingScan?.promise ?? structuredClone(inventory);
      case "disc_lease_snapshot": return [{ drive: "H", kind: "probe", kindLabel: "探测", percent: null }];
      case "disc_probe_drive": return { driveLetter: args.letter, kind: args.letter === "F" ? "audioCd" : "bluRay" };
      case "player_status": return { running: false, logTail: [] };
      case "probe_environment": return [];
      case "cd_tool_status": return { ready: true, missing: [], offsets: {} };
      case "cd_calibration_status": return calibration();
      case "cd_calibration_result": return { active, last: null, lastAuto: null };
      case "cd_auto_calibrate":
        active = { drive: args.drive, jobId: "auto-F", phase: "reading", percent: 20, message: "读取参考音轨" };
        return { jobId: active.jobId };
      case "cd_probe_toc": return {
        drive: args.letter, toc, identity: null, calibration: calibration(), offset: { available: false },
        cdText: null, offsetCandidates: [], htoaCandidateFrames: null, multiSession: false, diagnostics: [],
        discIds: { cddbId: null, mbDiscid: null, arId1: null, arId2: null },
      };
      case "makemkv_backup_status": return { active: null, last: null };
      case "disc_probe_status":
      case "cd_job_status":
      case "makemkv_rip_status": return { active: [], last: [], lastFinished: [] };
      default: throw Error("未模拟 " + cmd);
    }
  },
};

async function send(event, payload) {
  await act(() => {
    for (const [id, item] of listeners) {
      if (item.event === event) callbacks.get(item.handler)({ event, id, payload: { ...payload, at: new Date().toISOString() } });
    }
  });
}
const rip = (phase, percent, extra = {}) => send("cd://event", {
  jobId: "cd-1795996810000-0", drive: "F", track: 2, message: "抓轨事件", phase, percent, ...extra,
});
const refresh = () => one('.bs-sources-heading [aria-label="刷新光驱列表"]');
const summary = () => one(".cd-auto-calibration:not([hidden]) .cd-offset-row");
const tracks = () => all('.cd-table tbody tr');
const track = '[aria-label="轨道 1 曲名"]';

async function verify() {
  setSelectedDrive("F");
  await act(() => root.render(<StrictMode><App /></StrictMode>));
  check(summary()?.dataset.state === "unchecked" && button("检查校准"), "首次使用应有校准提示");
  check(!calls.some(([cmd]) => /^(cd_auto_calibrate|cd_calibration_status|cd_probe_toc|cd_rip_start|drive_self_test)$/.test(cmd)),
    "打开 CD 不得自动检查设备身份、校准、读 TOC 或抓轨");
  await click("检查校准");
  check(queries("cd_calibration_status").length === 1 && !queries("cd_probe_toc").length,
    "只检查本机偏移，不读 TOC");
  await click("保存音乐…");
  check(summary()?.dataset.state === "recommended" && button("自动校准") && summary().innerText.includes("联网"),
    "没有可用偏移时引导校准");
  check(summary().getBoundingClientRect().bottom <= tracks()[0].getBoundingClientRect().top &&
    queries("cd_calibration_status").length === 1, "校准应在曲目前，读取曲目不得再次查询状态");
  await fill(track, "曲目草稿");
  await fill('[aria-label="保存音乐的位置"]', "D:/Fixture");
  check(!button("保存音乐").disabled, "缺校准不强制阻塞抓轨");
  await click("自动校准");
  check(queries("cd_auto_calibrate").length === 1 && queries("cd_auto_calibrate")[0].drive === "F" &&
    queries("cd_auto_calibrate")[0].force === false && button("保存音乐").disabled &&
    button("重新读取曲目").disabled && button("取消校准"), "自动校准锁定本盘抓轨和重新读取");
  await send("cdcal://event", { jobId: "other", phase: "done", percent: 100, message: "其他设备" });
  check(button("取消校准"), "忽略其他任务的终态");
  effective = { ...effective, source: "saved_calibration", adopted: true, verified: true, offset: 6, summary: "本地校准" };
  active = null;
  await send("cdcal://event", { jobId: "auto-F", phase: "done", percent: 100, message: "已校准" });
  check(summary().dataset.state === "ready" && summary().innerText.includes("+6") && !button("保存音乐").disabled &&
    one(track).value === "曲目草稿" && queries("cd_probe_toc").length === 1, "校准后立即更新偏移且保留编辑");
  check(cdOffsetNotice(calibration(), "-12").state === "manual" && cdOffsetNotice(calibration(), "abc").title.includes("无效"),
    "手动覆盖优先，非法偏移不能显示为已校准");
  check(cdOffsetNotice({ effective: { ...effective, verified: false, needsConfirmation: true, adopted: false } }, null).state === "recommended",
    "需确认的候选不可算作已验证");
  check(cdOffsetNotice({ effective: { ...effective, source: "drive_offsets_table", offset: 0 } }, null).title.includes("官方"),
    "官方精确匹配的零偏移有效");

  // 监视器漏发的插盘、新设备、占用设备，不能改变用户正在编辑的 CD。
  inventory[1].mediaPresent = true;
  inventory.push(device("H", "BUSY"), device("I", "NEW"));
  pendingScan = Promise.withResolvers();
  await click(refresh());
  check(refresh().disabled && refresh().getAttribute("aria-busy") === "true", "刷新必须可见并防止重复提交");
  await act(() => pendingScan.resolve(structuredClone(inventory)));
  pendingScan = undefined;
  check(queries("disc_probe_drive").map((args) => args.letter).sort().join() === "F,G,I" &&
    queries("disc_probe_drive").every((args) => args.allowSpti === false), "只有新出现的空闲盘低权限识别一次");
  check(one('[data-drive="F"][aria-current]') && one(track).value === "曲目草稿" &&
    one('[data-drive="I"]').textContent.includes("蓝光"), "刷新识别新设备，不抢焦点");
  await click(refresh());
  check(queries("disc_probe_drive").length === 3 && queries("cd_probe_toc").length === 1,
    "再次刷新不重复读取已识别的媒体或 TOC");
  pendingScan = Promise.withResolvers();
  await click(refresh());
  await act(() => pendingScan.reject(Error("枚举失败")));
  pendingScan = undefined;
  check(one(track).value === "曲目草稿" && !refresh().disabled, "枚举失败不得删除旧列表和编辑");
  await click(refresh());

  await rip("reading", 23, { attempt: 2, maxAttempts: 3, round: 1 });
  const steps = () => all(".cd-phase");
  const stage = () => one('.cd-phase[aria-current="step"]');
  const progress = () => one('.cd-rip-progress [role="progressbar"]');
  check(steps().length === 6 && stage()?.textContent === "抓取音轨" &&
    all('.cd-phase[data-state="complete"]').length === 1 && one(".cd-step-spinner") &&
    progress().getAttribute("aria-valuenow") === "23" && one(".cd-rip-status").innerText.includes("2/3") &&
    tracks()[1].hasAttribute("aria-current"), "完整阶段、高亮当前音轨、尝试次数和真实进度");
  check(!one(track) && tracks()[0].innerText.includes("曲目草稿"), "抓轨期间应显示只读曲名");
  check(steps().every((s) => getComputedStyle(s).borderTopWidth === "0px") &&
    progress().getBoundingClientRect().bottom < tracks()[0].getBoundingClientRect().top && !summary(),
    "长专辑也应首先展示无外框的进度");
  await rip("reading", 23, { stallSeconds: 25, fallback: "overreadDisabled" });
  check(!one(".cd-step-spinner") && one(".cd-rip-progress").innerText.includes("25 秒"), "停滞时暂停转动");
  await rip("encoding", 63);
  check(stage()?.textContent === "FLAC 编码" && one(".cd-step-spinner"), "继续编码时恢复指示");
  await rip("verifying", 83);
  const checked = queries("cd_job_status").length;
  await click("刷新状态");
  check(queries("cd_job_status").length === checked + 1 && stage()?.textContent === "校验音频", "独立刷新任务状态");
  await rip("cancelled", 0, { track: null });
  check(!stage() && !one(".cd-step-spinner") && progress().getAttribute("aria-valuenow") === "83" &&
    one('.cd-phase[data-state="stopped"]').textContent.includes("校验音频"), "取消后保留最后的进度，停止活动指示");
  check(summary()?.dataset.state === "ready" && summary().innerText.includes("+6") && one(track).value === "曲目草稿",
    "结束抓轨不能把已更新的偏移还原成旧的曲目快照");
  await click("清空结果");
  inventory[0] = device("F", "DIFFERENT");
  await click(refresh());
  check(!one(track) && summary()?.dataset.state === "unchecked" && queries("disc_probe_drive").length === 4,
    "同一盘符换驱须清除旧校准状态和曲目，再识别新设备");
  inventory.splice(0);
  await click(refresh());
  check(!one(".bs-nav-item[data-drive]") && refresh(), "没有光驱也能刷新");
  await act(() => root.unmount());
}

verify().then(
  () => { document.querySelector("#result").textContent = "PASS"; },
  (error) => { document.querySelector("#result").textContent = error.stack ?? String(error); },
);
