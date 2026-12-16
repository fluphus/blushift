import { act, StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "../src/App";
import { RiskConfirmDialog } from "../src/components/makemkv/RiskConfirmDialog";
import { setSelectedDrive } from "../src/lib/selectedDrive";
import { verifyDriveOverview } from "./drive-overview.fixture";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const main = document.querySelector("main");
const root = createRoot(main);
const calls = [];
const callbacks = new Map();
const events = new Map();
let nextId = 0;
const leases = Promise.withResolvers();
const pendingDisc = Promise.withResolvers();
const drives = [
  { drive: "F", ready: false, mediaPresent: false, label: null },
  { drive: "G", ready: false, mediaPresent: true, label: null },
  { drive: "H", ready: true, mediaPresent: true, label: "BUSY" },
  { drive: "I", ready: true, mediaPresent: true, label: "EJECT" },
  { drive: "J", ready: true, mediaPresent: true, label: "MOVIE" },
];

window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
  unregisterListener(_event, id) { events.delete(id); },
};
window.__TAURI_INTERNALS__ = {
  metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
  transformCallback(callback) { callbacks.set(++nextId, callback); return nextId; },
  unregisterCallback(id) { callbacks.delete(id); },
  async invoke(command, args) {
    calls.push({ command, args });
    switch (command) {
      case "plugin:event|listen": events.set(++nextId, args); return nextId;
      case "plugin:event|unlisten": events.delete(args.eventId); return;
      case "plugin:window|is_maximized": return false;
      case "shell_set_language": return;
      case "disc_list_drives": return drives.map((drive) => ({ ...drive }));
      case "disc_lease_snapshot": return leases.promise;
      case "disc_probe_drive":
        if (args.letter === "I") return pendingDisc.promise;
        return { driveLetter: args.letter, kind: args.letter === "G" ? "audioCd" : "bluRay" };
      case "app_info": return { version: "test", platform: "Windows" };
      case "probe_environment": return [];
      case "player_status": return { running: false, logTail: [] };
      case "cd_tool_status": return { ready: true, missing: [], offsets: {} };
      case "drive_mode_settings_get": return { playbackSpeed: "quiet" };
      case "makemkv_backup_status": return { active: null, last: null };
      case "disc_probe_status":
      case "makemkv_rip_status":
      case "cd_job_status": return { active: [], last: [], lastFinished: [] };
      default: throw new Error("未模拟的命令 " + command);
    }
  },
};

const probes = () => calls.filter(({ command }) => command === "disc_probe_drive");
const driveButton = (id) => main.querySelector('[data-drive="' + id + '"]');
function check(condition, message) {
  if (!condition) throw new Error(message);
}

async function verify() {
  setSelectedDrive("F");
  await act(() => root.render(<StrictMode><App /></StrictMode>));
  check(!main.querySelector(".bs-brand svg"), "侧栏只保留文字");
  check(main.querySelector(".bs-wordmark")?.textContent === "Blushift", "字标必须保留完整名称");
  const darkMode = matchMedia("(prefers-color-scheme: dark)");
  const theme = () => document.documentElement.dataset.theme;
  check(theme() === (darkMode.matches ? "dark" : "light"), "默认跟随系统外观");
  check(driveButton("G")?.hasAttribute("aria-current"), "优先选择有盘但无文件系统的光驱");
  check(probes().length === 0, "获取租约之前不能自动识别");
  await act(() => leases.resolve([{ drive: "H", kind: "playback", kindLabel: "播放", percent: null }]));
  check(main.querySelector(".bs-brand.bs-state-probing"), "正在识盘时应优先于播放状态");
  check(probes().map(({ args }) => args.letter).sort().join() === "G,I,J", "空盘、忙盘或重复识别");
  check(probes().every(({ args }) => args.allowSpti === false), "启动时不允许提权");
  const hardwareOpen = () => main.querySelector("[aria-controls=drive-hardware]")?.getAttribute("aria-expanded") === "true";
  check(driveButton("G").textContent.includes("音乐 CD") && hardwareOpen(), "音乐 CD 默认展开硬件详情");
  const hub = main.querySelector(".bs-optical-hub");
  hub.scrollTop = hub.scrollHeight;
  await act(() => main.querySelector("[aria-controls=drive-hardware]").click());
  check(!hardwareOpen(), "收起只对当前设备生效");
  await act(() => driveButton("J").click());
  check(driveButton("J").textContent.includes("蓝光") && hardwareOpen() && hub.scrollTop === 0,
    "换驱后应保留蓝光识别结果、回到主操作并展开新设备的详情");

  drives[3] = { drive: "I", ready: false, mediaPresent: false, label: null };
  await act(() => {
    for (const [id, { event, handler }] of events) {
      if (event === "disc://event") {
        callbacks.get(handler)?.({ id, event, payload: { kind: "ejected", drive: "I", at: new Date().toISOString() } });
      }
    }
  });
  await act(() => pendingDisc.resolve({ driveLetter: "I", kind: "dvd" }));
  check(main.querySelector(".bs-brand.bs-state-playing"), "识盘完成后应恢复播放状态");
  check(driveButton("I").textContent.includes("无盘"), "弹出后旧识别结果应失效");
  check(driveButton("J").hasAttribute("aria-current"), "后台识别不能改变用户选择");
  check(probes().length === 3, "切换光驱或刷新列表不应重新扫描");
  const forbidden = /^(?:headless_|cd_list_drives|scsi_probe_drive|drive_standard_info|drive_mode_apply|cd_probe_toc|disc_list_titles|player_start|cd_rip_start|makemkv_(rip|backup)_start|ps(3|_disc)_workflow_run)/;
  const unexpected = calls.find(({ command }) => forbidden.test(command));
  check(!unexpected, "启动期间不应调用 " + unexpected?.command);
  // H 正在播放，硬件刷新不可用。切换来源仍会更新系统的介质状态。
  const refreshDrive = async () => {
    await act(() => driveButton("F").click());
    await act(() => driveButton("J").click());
  };
  drives[4] = { drive: "J", ready: false, label: null };
  await refreshDrive();
  check(driveButton("J").textContent.includes("蓝光"), "设备忙、卷不可读不等于退盘");
  drives[4].mediaPresent = false;
  await refreshDrive();
  check(driveButton("J").textContent.includes("无盘") && hardwareOpen() &&
    main.querySelectorAll("#drive-hardware .hw-section").length === 2,
    "漏发退盘事件时，明确的空托盘状态应清除旧盘并展开硬件详情");
  await act(() => main.querySelector('[data-source="local"]').click());
  const images = Array.from(main.querySelectorAll(".media-start-more button"))
    .find((button) => button.textContent === "PlayStation 镜像");
  check(images, "本地文件缺少游戏镜像入口");
  await act(() => images.click());
  const field = main.querySelector(".ps-section:not([hidden]) #ps-disc-sourcePath");
  check(field, "应直接进入镜像工具");
  const picker = field.nextElementSibling;
  const before = field.getBoundingClientRect();
  check(before.height > 0 && before.height === picker.getBoundingClientRect().height, "路径框与选择按钮应同高");
  field.focus();
  check(getComputedStyle(field).boxShadow !== "none" || getComputedStyle(field).outlineStyle !== "none", "输入焦点应可见");
  check(before.y === field.getBoundingClientRect().y && before.height === field.getBoundingClientRect().height,
    "编辑时表单不应跳动");
  const draft = "D:/日本語/保存音乐/{0} $&.iso";
  await act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(field, draft);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
  const hardwareCalls = () => calls.filter(({ command }) => forbidden.test(command) || command === "disc_probe_drive").length;
  const beforeSwitch = hardwareCalls();
  await act(() => main.querySelector('[title="高级工具与设置"]').click());
  const select = main.querySelector("#ui-language");
  check(select && select.options.length === 4 && select.value === "zh-CN", "设置中应能选系统语言和三种界面语言");
  const preset = main.querySelector("#mkv-raw-preset");
  const presetArgs = main.querySelector("#mkv-raw-args");
  await act(() => {
    preset.value = "list";
    preset.dispatchEvent(new Event("change", { bubbles: true }));
  });
  check(presetArgs.value === "-r\nlist", "按固定 ID 选定示例");
  window.__BLUSHIFT_SYSTEM_LANGUAGE__ = "ja";
  for (const [choice, language, label, lease] of [
    ["en", "en", "Language", "Play"],
    ["ja", "ja", "表示言語", "再生"],
    ["zh-CN", "zh-CN", "界面语言", "播放"],
    ["system", "ja", "表示言語", "再生"],
    ["zh-CN", "zh-CN", "界面语言", "播放"],
  ]) {
    await act(() => {
      select.value = choice;
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    check(main.querySelector("#ui-language") === select && select.value === choice, "切换语言不能重新挂载设置页");
    check(document.documentElement.lang === language && select.labels[0].textContent === label, "语言与文档标记应同步");
    check(localStorage.getItem("blushift.language") === (choice === "system" ? null : choice), "系统语言不应保留手动偏好");
    check(calls.filter(({ command }) => command === "shell_set_language").at(-1)?.args.language === language, "托盘语言同步");
    check(main.querySelector(".bs-lease-pill")?.textContent.includes(lease), "既有播放状态未同步语言");
    check(preset.value === "list" && presetArgs.value === "-r\nlist", "切换语言不能更改原始命令示例");
    check(field.isConnected && field.value === draft, "切换语言丢失了镜像草稿");
    check(main.querySelector(".bs-brand.bs-state-playing"), "语言切换影响了播放状态");
  }
  check(!calls.some(({ command }) => command === "makemkv_raw_run"), "修改示例及切换语言不执行原始命令");
  check(hardwareCalls() === beforeSwitch, "语言切换不得重新探测、启动或取消光盘任务");
  await act(() => main.querySelector('[data-source="local"]').click());
  check(field.getBoundingClientRect().height && field.value === draft, "返回工具后应保留原路径");
  await act(() => main.querySelector(".ps-toolbar button").click());
  check(main.querySelector(".ps-workspace").hidden, "返回后镜像工具仍在显示");
  check(probes().length === 3, "查看镜像工具不应读取光驱");
  await act(() => main.querySelector('[title="高级工具与设置"]').click());
  const choices = main.querySelectorAll("#adv-appearance button");
  check(choices.length === 3, "系统、浅色和深色三个选项均可见");
  for (const [i, mode] of [[2, "dark"], [1, "light"], [0, "system"]]) {
    await act(() => choices[i].click());
    check(choices[i].getAttribute("aria-pressed") === "true", "选中的外观应同步");
    check(localStorage.getItem("blushift.appearance") === (i ? mode : null), "应记住手动选择");
    check(theme() === (i ? mode : darkMode.matches ? "dark" : "light"), "手动外观应立即生效");
  }
  const modes = main.querySelectorAll('#adv-makemkv-firmware [aria-label="固件工具动作"] button');
  check(modes.length === 5 && !main.querySelector("#mkv-fw-drive"), "列出光驱时不显示多余的目标字段");
  await act(() => modes[3].click());
  const address = main.querySelector("#mkv-fw-tipsaddr");
  await act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(address, "fixture");
    address.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(() => modes[0].click());
  await act(() => main.querySelector("#adv-makemkv-firmware .mkv-run-actions button").click());
  const query = main.querySelector("dialog:modal");
  check(query && !query.querySelector("input") && !query.textContent.includes("fixture"),
    "切换到查询时，隐藏字段不能阻止预览或进入命令");
  await act(() => query.dispatchEvent(new Event("cancel", { cancelable: true })));
  check(!calls.some(({ command }) => command === "makemkv_firmware_run"), "查看命令后取消不能访问设备");

  let confirmed = 0;
  let cancelled = 0;
  async function openConfirmation(acknowledgement) {
    await act(() => root.render(<StrictMode><RiskConfirmDialog key={String(acknowledgement)}
      title="核对参数" detail="example" acknowledgement={acknowledgement}
      onConfirm={() => confirmed++} onCancel={() => cancelled++}>
      示例
    </RiskConfirmDialog></StrictMode>));
    const dialog = main.querySelector("dialog:modal");
    check(dialog && document.activeElement?.textContent === "取消", "确认框应锁定焦点并默认选中取消");
    return dialog;
  }
  const ordinary = await openConfirmation();
  check(!ordinary.querySelector("input"), "普通操作无需重复勾选说明");
  await act(() => ordinary.querySelector(".btn.primary").click());
  const custom = await openConfirmation("我已核对目标设备");
  const run = custom.querySelector(".btn.danger");
  check(confirmed === 1 && run.disabled, "自定义命令应等待用户核对目标");
  await act(() => custom.querySelector("input").click());
  check(!run.disabled && confirmed === 1, "勾选不应执行命令");
  await act(() => custom.dispatchEvent(new Event("cancel", { cancelable: true })));
  check(cancelled === 1 && confirmed === 1, "取消不能执行命令");
  await verifyDriveOverview(root, main, check);
  await act(() => root.unmount());
}

verify().then(
  () => { document.querySelector("#result").textContent = "PASS"; },
  (error) => { document.querySelector("#result").textContent = error.stack ?? String(error); },
);
