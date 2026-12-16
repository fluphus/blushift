import { act, StrictMode } from "react";
import App from "../src/App";
import { clearDiscProbeCache } from "../src/lib/pageProbeCache";
import { setSelectedDrive } from "../src/lib/selectedDrive";

const wait = () => act(() => new Promise((resolve) => setTimeout(resolve, 250)));

function settings(playbackSpeed = "quiet", ripPureRead = "perfect") {
  const nv = ripPureRead !== "off";
  return {
    playbackSpeed, ripSpeed: "performance", ripPureRead,
    plans: {
      playback: { speedProfile: playbackSpeed, pureRead: null, nvWrite: false, requiresConfirm: false },
      rip: { speedProfile: "performance", pureRead: nv ? ripPureRead : null, nvWrite: nv, requiresConfirm: nv },
    },
  };
}

function empty(drive, vendor, product) {
  const identity = vendor ? { vendor, product, revision: "1.53" } : undefined;
  return { drive, identity, label: null, mediaPresent: false, ready: false };
}

function details(drive, vendor, status) {
  const other = drive === "G" ? "F" : "G";
  return {
    selectedDrive: drive + ":",
    drives: [
      { driveLetter: other, vendor: "PIONEER", product: "WRONG DRIVE" },
      { driveLetter: drive, vendor, product: "BD-RE", serial: "SIM-" + drive },
    ],
    infoExitCode: 0, infoOutcome: "completed",
    info: { status, templateStatus: "Enabled", drivePlatform: "RS8801",
      dvdAllRegions: true, bdRawDataRead: false, bdRawMetadataRead: null, unrestrictedReadSpeed: true },
    unavailable: [], rawText: "SDF " + drive,
  };
}

// 复用启动测试的纯内存 Tauri 桥。所有读取、保存、写档和忙碌状态都来自本地合成数据。
export async function verifyDriveOverview(root, main, check) {
  clearDiscProbeCache();
  setSelectedDrive("F");
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const calls = [];
  const list = [empty("F", " PIONEER ", "BDR-211M"), empty("G", "LG", "BD-RE"), empty("H"), empty("I")];
  let policy = settings();
  let pending = null;
  const tests = () => calls.filter(({ cmd }) => cmd === "drive_self_test");
  const testResult = (drive) => ({
    drive, status: "GOOD", supported: true, statusLabel: "自检通过（SCSI GOOD，无错误 Sense）", message: "已验证 " + drive,
    senseKey: null, senseCode: null, scsiStatus: 0, elapsedMs: 100, timeoutSeconds: 120,
    inquiry: null, raw: { sendDiagnosticCdb: "00", inquiryHex: "00" }, notes: [], error: null,
  });
  let testReply = Promise.withResolvers();
  const queries = () => calls.filter(({ cmd }) => cmd === "makemkv_drive_details").map(({ args }) => args.drive);
  const actions = () => calls.filter(({ cmd }) => cmd === "drive_mode_apply");
  const overview = () => main.querySelector(".drive-overview");
  const button = (text, scope = overview()) => [...scope.querySelectorAll("button")]
    .find((node) => node.textContent.trim() === text);
  const click = async (node) => {
    check(node && !node.disabled, "未找到可用控件 " + (node?.textContent || overview()?.textContent));
    await act(() => node.click());
  };
  const select = (id) => click(main.querySelector('[data-drive="' + id + '"]'));
  const refresh = () => click(overview().querySelector('[aria-label="刷新当前光驱信息"]'));
  window.__TAURI_INTERNALS__.invoke = async (cmd, args) => {
    calls.push({ cmd, args });
    switch (cmd) {
      case "disc_list_drives": return structuredClone(list);
      case "disc_lease_snapshot": return [{ drive: "I", kind: "probe", kindLabel: "探测", percent: null }];
      case "makemkv_drive_details":
        if (pending) return pending.promise;
        if (args.drive === "H") throw new Error("[MAKEMKV_MISSING] 未找到 MakeMKV");
        return details(args.drive, list.find((d) => d.drive === args.drive)?.identity?.vendor,
          args.drive === "F" ? "Enabled" : "Unsupported");
      case "drive_mode_settings_get": return policy;
      case "drive_self_test": return testReply.promise;
      case "drive_standard_info": return {
        drive: args.letter, queriedAt: "2026-03-05T22:13:30.012Z",
        scsi: { firmwareDate: "2025-04-13", inquiry: { isOptical: true, vendor: "PIONEER" } },
        highestAacs: { value: 77 },
      };
      case "drive_mode_settings_set":
        policy = settings(args.update.playbackSpeed ?? policy.playbackSpeed, args.update.ripPureRead ?? policy.ripPureRead);
        return policy;
      case "drive_mode_apply":
        return { drive: args.letter, ok: true, pureReadCapability: { supported: true }, pureReadError: null, message: "模拟" };
      default: return invoke(cmd, args);
    }
  };

  await act(() => root.render(<StrictMode><App /></StrictMode>));
  check(overview()?.textContent.includes("BDR-211M") && overview().textContent.includes("固件 1.53") &&
    button("Pioneer 设置"), "无盘时也必须显示系统身份和 Pioneer 入口");
  check(main.querySelector(".disc-start")?.textContent.includes("请放入光盘"), "硬件摘要不替代空托盘引导");
  await wait();
  check(queries().join() === "F", "只应查询当前光驱一次");
  check(overview().textContent.includes("LibreDrive 已启用") && overview().textContent.includes("DVD 全区"),
    "来源页应直接显示状态和支持的能力");
  const expanded = () => button("硬件详情").getAttribute("aria-expanded") === "true";
  check(expanded() && !overview().querySelector("#drive-hardware").inert, "空托盘应默认展开硬件详情");
  check(overview().querySelectorAll(".hw-section").length === 2 &&
    overview().scrollWidth <= overview().clientWidth + 1, "空托盘只显示两组设备信息，不应出现横向滚动");
  const fields = Object.fromEntries([...overview().querySelectorAll(".hw-info-cell")]
    .map((node) => [node.querySelector("dt").textContent, node.querySelector("dd").textContent]));
  check(fields["序列号"] === "SIM-F" && fields["驱动器平台"] === "RS8801" &&
    fields["BD 原始数据读取"] === "不支持" && fields["BD 原始元数据读取"] === "未知", "详细能力异常");
  check(["设备标识", "设备路径", "固件日期", "SDF 模板状态", "SDF 识别串", "最高 AACS 版本"]
    .every((label) => fields[label]), "硬件字段即使没有值也要显示");
  const motion = matchMedia("(prefers-reduced-motion: no-preference)").matches;
  const animates = (node) => getComputedStyle(node).transitionDuration.split(",").some((duration) => parseFloat(duration) > 0);
  check(animates(button("硬件详情")) === motion && animates(overview().querySelector("#drive-hardware")) === motion,
    "按钮与展开动画需要遵循系统减少动态效果设置");
  const tools = main.querySelector(".media-options");
  const tray = main.querySelector("#drive-options");
  check(tools.getAttribute("aria-expanded") === "false" && tray.inert, "光驱选项初始应收起");
  await click(tools);
  check(!tray.inert && tray.querySelector("select") && tools.getAttribute("aria-expanded") === "true",
    "光驱选项展开后应可操作");
  await click(tools);
  check(tray.inert && tools.getAttribute("aria-expanded") === "false", "收起中的选项应立刻失去焦点能力");
  for (const transition of tray.getAnimations()) transition.finish();
  const initialPosition = button("硬件详情").getBoundingClientRect();
  await click(button("硬件详情"));
  for (const animation of overview().querySelector("#drive-hardware").getAnimations()) animation.finish();
  const foldedPosition = button("硬件详情").getBoundingClientRect();
  check(initialPosition.x === foldedPosition.x && initialPosition.y === foldedPosition.y,
    "展开和收起不能让操作按钮跳位");
  check(!expanded() && overview().querySelector("#drive-hardware").inert, "收起后不能聚焦或操作隐藏控件");
  await click(button("Pioneer 设置"));
  await click(button("Pioneer 设置"));
  check(!expanded(), "从调校返回时应尊重手动收起");
  await click(button("硬件详情"));
  await click(button("Pioneer 设置"));
  await click(button("Pioneer 设置"));
  check(expanded() && queries().join() === "F", "再次展开不能重复读设备");
  await click(button("Pioneer 设置"));
  check(button("静音") && button("性能") && button("Master") && button("应用抓取档").disabled,
    "Pioneer 常用档位和写入确认必须可见");
  check(!calls.some(({ cmd }) => /^(drive_helper_status|drive_mode_apply|drive_mode_probe|drive_mode_settings_set|scsi_probe_drive|disc_probe_drive|drive_standard_info|cd_probe_toc)$/.test(cmd)),
    "空托盘启动、查看硬件和打开策略不应提权、读盘或修改策略");
  await click(overview().querySelector('input[type="checkbox"]'));
  policy = settings("quiet", "master");
  await click(button("应用抓取档"));
  check(!actions().length && button("应用抓取档").disabled, "旧确认不能应用新的持久档");
  await click(button("性能", overview().querySelector('[aria-label="播放速度"]')));
  check(button("应用播放档").disabled, "不能在有未保存修改时套用旧策略");
  for (const rocker of overview().querySelectorAll(".bs-rocker")) {
    check(rocker.querySelectorAll('[aria-pressed="true"]').length === 1 && rocker.scrollWidth <= rocker.clientWidth + 1,
      "Pioneer 的两档和三档选中底色不能超出控件");
  }
  await click(button("保存策略"));
  const save = calls.filter(({ cmd }) => cmd === "drive_mode_settings_set");
  check(save.length === 1 && JSON.stringify(save[0].args.update) === '{"playbackSpeed":"performance"}' &&
    actions().length === 0, "保存偏好只能提交改动，不能应用到光驱");
  await click(button("应用播放档"));
  check(actions().length === 1 && actions()[0].args.letter === "F" && actions()[0].args.confirm === false,
    "只允许在当前设备临时切换播放档");
  await click(overview().querySelector('input[type="checkbox"]'));
  await click(button("应用抓取档"));
  check(actions()[1].args.confirm === true && actions()[1].args.letter === "F" &&
    button("应用抓取档").disabled, "持久档确认只对当前设备的一次操作有效");
  await click(button("硬件详情"));
  await click(button("读取完整规格"));
  const specs = calls.filter(({ cmd }) => cmd === "drive_standard_info");
  check(specs.length === 1 && specs[0].args.letter === "F" && overview().textContent.includes("2025-04-13"),
    "只有显式点击后才读当前光驱的完整规格");
  check(overview().querySelector(".hw-info-bar").textContent.includes("2026-03-05 22:13:30.012") &&
    overview().querySelectorAll(".hw-section").length === 2, "应保留完整的 UTC 查询时间，空托盘不编造光盘信息");
  check(!main.querySelector('.bs-nav [title="硬件诊断"]') &&
    main.querySelector('[data-drive="F"] .bs-nav-text').textContent === "F:" &&
    main.querySelector(".media-toolbar .bs-page-title").textContent === "F:", "来源与页头只显示盘符");
  await click(button("硬件自检"));
  check(tests().length === 0 && overview().textContent.includes("独占光驱"), "仅打开说明不能触发自检");
  await click(button("执行自检"));
  check(main.querySelector('[aria-label="弹出光盘"]').disabled, "自检未结束前禁止弹出托盘");
  check(tests().length === 1 && tests()[0].args.letter === "F" &&
    overview().querySelector(".drive-test button").disabled, "只能自检指定的设备，不能重复启动");
  await act(() => testReply.resolve(testResult("F")));
  check(overview().querySelector(".drive-test-line [role=status]")?.textContent.startsWith("自检通过") &&
    button("重新自检")?.closest(".drive-test-line")?.querySelector('[data-tone="ok"]'), "执行处直接显示简短自检结论");
  check(overview().textContent.includes("已验证 F") && button("复制诊断结果"), "可以查看和复制当前设备自检证据");
  await click(main.querySelector('button[aria-label="光驱选项"]'));
  await click(button("批量诊断", main.querySelector("#drive-options")));
  await wait();
  check(!overview() && !main.querySelector(".pioneer-settings") && !main.querySelector(".drive-test") &&
    main.querySelector('[aria-label="光驱硬件规格全览"]') && queries().join() === "F",
    "批量诊断应复用设备快照，自检和调校仅在来源页显示");
  check(!calls.some(({ cmd }) => /^(scsi_probe_drive|disc_probe_drive|drive_helper_status)$/.test(cmd)) &&
    calls.filter(({ cmd }) => cmd === "drive_standard_info").length === 1, "切页不能启动提权或批量读取");
  await select("G");
  await wait();
  check(expanded() && !button("Pioneer 设置") && overview().textContent.includes("LibreDrive 不支持"), "不能串用其他光驱的厂商和能力");
  await click(button("硬件自检"));
  check(!overview().textContent.includes("已验证 F") && button("执行自检"), "不同设备不能共享自检结果");
  await select("I");
  await wait();
  check(!queries().includes("I") && !button("Pioneer 设置"), "忙盘不应启动设备查询");
  await click(button("硬件自检"));
  check(button("执行自检").disabled && tests().length === 1, "忙盘禁止启动硬件自检");
  await select("H");
  await wait();
  check(overview().textContent.includes("LibreDrive 未知") && !button("Pioneer 设置"), "工具缺失时不能推断不支持或厂商");
  await select("F");
  await wait();
  check(queries().join() === "F,G,H" && button("Pioneer 设置"), "回到同一设备应复用设备信息");
  check(overview().textContent.includes("已验证 F"), "切换设备后保留原设备的自检结果");
  pending = Promise.withResolvers();
  await refresh();
  await wait();
  check(queries().join() === "F,G,H,F", "只刷新指定设备");
  await select("G");
  list[0] = empty("F", "LG", "REPLACED");
  await select("F");
  await act(() => pending.resolve(details("F", "PIONEER", "Enabled")));
  pending = null;
  await wait();
  check(!button("Pioneer 设置") && overview().textContent.includes("REPLACED") &&
    !overview().textContent.includes("WRONG DRIVE"), "旧设备迟到的结果不能覆盖同盘符的新光驱");
  check(!overview().textContent.includes("已验证 F"), "换驱后清除旧设备自检");
  testReply = Promise.withResolvers();
  await click(button("硬件自检"));
  await click(button("执行自检"));
  list[0] = empty("F", "LG", "NEW DRIVE");
  await click(main.querySelector('[aria-label="刷新光驱列表"]'));
  await act(() => testReply.resolve(testResult("F")));
  await wait();
  check(!overview().textContent.includes("已验证 F") && overview().textContent.includes("NEW DRIVE"),
    "同盘符换驱不能接收上台光驱的自检结果");
  await click(button("硬件自检"));
  for (const [status, supported, expected] of [
    ["SELF_TEST_TIMEOUT", null, "自检超时"],
    ["SELF_TEST_UNSUPPORTED", false, "设备不支持自检"],
    ["SELF_TEST_FAILED", true, "光驱报告自检失败"],
  ]) {
    testReply = Promise.withResolvers();
    await click(button("执行自检") ?? button("重新自检"));
    await act(() => testReply.resolve({
      ...testResult("F"), status, supported, statusLabel: expected, message: "自检记录",
      notes: [{ code: "retry", message: "已重试一次" }],
    }));
    const result = overview().querySelector(".drive-test");
    check(result.querySelector("[role=status]")?.textContent.startsWith(expected) &&
      result.textContent.includes("已重试一次"), "应区分自检状态并保留重试说明 " + status);
    check(supported !== null || (!result.textContent.includes("不支持") && result.textContent.includes("未判定")),
      "不能把超时当作设备不支持自检");
  }
  await click(main.querySelector('[data-source="local"]'));
  check(!overview(), "本地媒体上不能显示光驱信息");
  window.__TAURI_INTERNALS__.invoke = invoke;
}
