import { act, StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "../src/App";
import { setSelectedDrive } from "../src/lib/selectedDrive";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const main = document.querySelector("main");
const root = createRoot(main);
const one = (selector) => main.querySelector(selector);
const all = (selector) => [...main.querySelectorAll(selector)];
const check = (ok, message) => {
  if (!ok) throw new Error(message + "\\n" + one(".bs-sidebar")?.innerText);
};

let now = Date.UTC(2026, 0, 1);
Date.now = () => now;
let nextId = 0;
const callbacks = new Map();
const listeners = new Map();
const calls = [];
const start = Promise.withResolvers();
const cancel = Promise.withResolvers();
const psRun = Promise.withResolvers();
let videoActive = false;
const video = {
  jobId: "video-f", drive: "F", source: "disc:0", outputDir: "D:/Test", phase: "ripping",
  startedAt: new Date(now).toISOString(), titleId: 2, titleIndex: 0, titleCount: 1, titlePercent: 10,
  percent: 10, message: "保存正片", hkStalled: false, stalled: false, stallKind: null, stalledSeconds: null,
};
const backup = {
  jobId: "backup-h", source: "disc:2", drive: "H", phase: "backup", startedAt: video.startedAt,
  percent: 70, bytes: null, message: "整盘备份", done: false, failed: false, errorCode: null,
  errorMessage: null, hkStalled: false, stalled: false, stallKind: null, stalledSeconds: null,
};
let backupActive = false;
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
  unregisterListener(_event, id) { listeners.delete(id); },
};
window.__TAURI_INTERNALS__ = {
  metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
  transformCallback(handler) { callbacks.set(++nextId, handler); return nextId; },
  unregisterCallback(id) { callbacks.delete(id); },
  async invoke(command, args) {
    calls.push({ command, args });
    switch (command) {
      case "plugin:event|listen": listeners.set(++nextId, args); return nextId;
      case "plugin:event|unlisten": listeners.delete(args.eventId); return;
      case "plugin:window|is_maximized": return false;
      case "app_info": return { version: "test", platform: "Windows" };
      case "disc_list_drives": return ["F", "G", "H", "J"].map((drive) =>
        ({ drive, ready: true, mediaPresent: true, label: "TEST_" + drive }));
      case "disc_lease_snapshot":
      case "probe_environment":
      case "vendor_links": return [];
      case "player_status": return { running: false, logTail: [] };
      case "disc_probe_drive": return args.letter === "J"
        ? { driveLetter: "J", kind: "data", playStation: "ps3", label: "TEST_J" }
        : { driveLetter: args.letter, kind: args.letter === "G" ? "audioCd" : "bluRay" };
      case "platform_support_config_get": return {
        settings: { rawOnly: true, externalToolsEnabled: false, keyDir: null, ps3OutputRoot: null },
        tools: [], platforms: [], settingsPath: "fixture", warning: null, legalNotice: "",
      };
      case "ps3_workflow_run": return psRun.promise;
      case "ps3_task_cancel": psRun.reject(new Error("已取消")); return true;
      case "drive_mode_settings_get": return { playbackSpeed: "quiet" };
      case "cd_tool_status": return { ready: true, missing: [], offsets: {} };
      case "disc_probe_status":
      case "cd_job_status": return { active: [], last: [], lastFinished: [] };
      case "disc_list_titles": return {
        drive: "F", source: "disc:0", discIndex: 0, cached: false, elapsedMs: 30,
        disc: { name: "测试", mediaKind: "blu_ray", discId: "MOCK_F", titlesCount: 1 },
        titles: [{ id: 2, name: "正片", durationSeconds: 7200, durationLabel: "2:00:00", sizeBytes: 18000000000,
          chapters: 12, sourceMpls: 100, outputName: "test.mkv", suspectedFake: false, fakeReasons: [],
          fakeReports: [], videoStreams: 1, audioStreams: 1, subtitleStreams: 1, videoResolution: "1080p" }],
        hk: { attempted: false, failed: false, stalled: false }, fakeDiagnostics: [], messages: [], diagnostics: [],
        parser: { parsedLines: 24, unknownLines: 0 },
      };
      case "disc_title_thumbnails": return { frames: [], sessionStarted: false, cancelled: false };
      case "makemkv_rip_start": return start.promise;
      case "makemkv_rip_status": return { active: videoActive ? [video] : [], last: [] };
      case "makemkv_backup_status": return { active: backupActive ? backup : null, last: null };
      case "cd_rip_cancel": return cancel.promise;
      case "makemkv_backup_cancel":
      case "makemkv_rip_cancel": return;
      default: throw new Error("未模拟 " + command);
    }
  },
};

function send(event, payload) {
  const entries = [...listeners].filter(([, entry]) => entry.event === event);
  check(entries.length === 1, "事件通道需要复用 " + event);
  const [id, { handler }] = entries[0];
  callbacks.get(handler)({ id, event, payload: { ...payload, at: new Date(now).toISOString() } });
}
const bd = (patch) => send("bdrip://event", { ...video, ...patch });
const cd = (framesRead, phase = "reading") => send("cd://event", {
  drive: "G", jobId: "audio-g", phase, percent: framesRead / 2000, track: 1, message: "读取音轨",
  framesRead, framesTotal: 200000, round: 0,
});
const row = (drive) => all(".bs-rip-row").find((line) => line.querySelector(".bs-rip-source").textContent === drive + ":");
const click = async (button) => {
  check(button && !button.disabled && button.getClientRects().length, "按钮不可用 " + button?.outerHTML);
  await act(() => button.click());
};

async function fillOutput(selector) {
  const output = one(selector);
  check(output, "未找到输出目录 " + selector);
  await act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(output, "D:/Test");
    output.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function verify() {
  setSelectedDrive("F");
  await act(() => root.render(<StrictMode><App /></StrictMode>));
  const status = one(".bs-sidebar > .bs-rip-status");
  check(status?.innerText.includes("空闲") && !one(".bs-rip-row"), "空闲时也应常驻");
  await click(all(".media-start-actions button").find((el) => el.textContent.includes("保存视频")));
  await fillOutput("#disc-rip-output");
  await click(one(".rip-output button.btn.primary"));
  check(calls.find((call) => call.command === "makemkv_rip_start")?.args.request.titleIds.join() === "2",
    "应按本盘选中标题启动任务");
  // 在启动命令返回前切盘，并让第一条进度先于命令结果到达。
  await click(one(".media-modes [data-drive=G]"));
  videoActive = true;
  await act(() => { bd(); cd(10000); });
  await act(() => start.resolve(video));
  check(all(".bs-rip-row").length === 2 && !status.innerText.includes("MB/s"), "样本不足不可填零");
  now += 2000;
  await act(() => { bd({ percent: 10.2 }); cd(11500); });
  check(row("F").innerText.includes("18.0 MB/s") && row("F").innerText.includes("4.0×"), "F 盘用启动时的标题大小");
  check(row("G").innerText.includes("1.8 MB/s") && row("G").innerText.includes("10.0×"), "G 盘使用 CD 帧计数");
  check(status.innerText.includes("共 19.8 MB/s"), "仅累加字节速率");
  const { bottom } = status.getBoundingClientRect();
  check(bottom <= innerHeight && bottom > innerHeight - 32 && !one(".bs-workspace-col .bs-rip-status"), "常驻左下角");
  await click(one(".bs-nav-item[title=高级工具与设置]"));
  const nav = one(".bs-nav");
  nav.scrollTop = nav.scrollHeight;
  check(one(".bs-rip-status") === status && status.getBoundingClientRect().bottom === bottom, "切页和导航滚动不能移动进度");
  for (const name of ["G", "F"]) {
    await click(row(name).querySelector(".bs-rip-jump"));
    check(one(".media-modes [aria-current=page]")?.dataset.drive === name, "任务跳转到了错误的光驱 " + name);
  }

  check(one('[aria-label="MKV 抓取进度"] .card-meta')?.textContent.includes("已用 00:02"), "任务页保留已用时间");
  now += 100;
  await act(() => bd({ phase: "hashing", percent: 100 }));
  check(row("F").innerText.includes("校验中") && !row("F").innerText.includes("MB/s"), "校验应立即清除速度");
  check(row("G").innerText.includes("1.8 MB/s") && !status.innerText.includes("共 "), "不能把不完整的数据当成总速度");
  await click(row("G").querySelector(".bs-rip-stop"));
  const stops = () => calls.filter(({ command }) => command.endsWith("_cancel"));
  check(stops().length === 1 && stops()[0].command === "cd_rip_cancel" &&
    stops()[0].args.jobId === "audio-g" && stops()[0].args.drive === "G", "仅按任务和光驱取消 CD");
  check(row("G").querySelector(".bs-rip-stop").disabled && !row("F").querySelector(".bs-rip-stop").disabled,
    "停止请求只锁定一项");
  await act(() => { cancel.resolve(); cd(11500, "cancelled"); });
  check(!row("G") && row("F") && one(".media-modes [aria-current=page]")?.dataset.drive === "F", "结束一个任务不切盘");
  videoActive = false;
  await act(() => bd({ phase: "cancelled" }));
  check(!one(".bs-rip-row") && status.innerText.includes("空闲"), "终态后回到空闲");

  backupActive = true;
  await act(() => send("makemkvbackup://event", backup));
  now += 2000;
  await act(() => send("makemkvbackup://event", { ...backup, percent: 70.2 }));
  check(row("H").innerText.includes("6.0%/分") && !status.innerText.includes("MB/s"), "无字节计数时显示进度速率");
  await click(row("H").querySelector(".bs-rip-stop"));
  check(stops().at(-1).command === "makemkv_backup_cancel" && stops().at(-1).args.jobId === "backup-h",
    "整盘备份使用自己的取消接口");
  backupActive = false;
  await act(() => send("makemkvbackup://event", { ...backup, phase: "cancelled", failed: true }));

  await click(one(".media-modes [data-drive=J]"));
  await fillOutput("#ps3-workflow-outputDir");
  await click(one(".ps-section:not([hidden]) .btn.primary"));
  const taskId = calls.find((call) => call.command === "ps3_workflow_run")?.args.taskId;
  check(taskId && row("J"), "PS3 启动后加入常驻栏");
  const ps = (phase, processedBytes, totalBytes, id = taskId) => send("platforms://progress", {
    taskId: id, phase, processedBytes, totalBytes, fraction: processedBytes / totalBytes, message: phase,
  });
  await act(() => ps("raw", 5e8, 1e9));
  await click(one(".bs-nav-item[title=高级工具与设置]"));
  now += 2000;
  await act(() => ps("raw", 5.4e8, 1e9));
  check(row("J").innerText.includes("20.0 MB/s") && !row("J").innerText.includes("×"), "字节计数只提供吞吐量");
  await act(() => ps("verify", 1, 8, "old-task"));
  check(row("J").innerText.includes("20.0 MB/s"), "旧任务不能盖掉当前速度");
  await act(() => ps("verify", 2, 8));
  check(!row("J").innerText.includes("MB/s") && !row("J").querySelector("[role=progressbar]"),
    "不能把校验文件数算成字节速率");
  await click(row("J").querySelector(".bs-rip-jump"));
  check(one(".media-modes [aria-current=page]")?.dataset.drive === "J", "PS3 跳转");
  await click(row("J").querySelector(".bs-rip-stop"));
  check(stops().at(-1).args.taskId === taskId && !row("J"), "停止原来的 PS3 任务并退出侧栏");
  await act(() => root.unmount());
}

verify().then(
  () => { document.querySelector("#result").textContent = "PASS"; },
  (error) => { document.querySelector("#result").textContent = error.stack ?? String(error); },
);
